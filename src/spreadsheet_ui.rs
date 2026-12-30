//! Read-only spreadsheet view state and egui rendering.
use crate::preferences::DecimalSeparator;
use crate::xlsx::SpreadsheetModel;
use crate::{tfm, tr};
use eframe::egui;

#[derive(Default)]
pub struct SpreadsheetDocument {
    pub sheets: Vec<SpreadsheetModel>,
    pub selected_sheet: usize,
    pub selected_cell: Option<(usize, usize)>,
    /// Bounded preview window moved by Find, independent of mouse selection.
    pub preview_anchor: Option<(usize, usize)>,
    pub editor: Option<crate::workbook_edit::WorkbookEditor>,
    pub formats:
        std::collections::BTreeMap<crate::workbook_edit::CellKey, crate::workbook_edit::CellFormat>,
    pub input_id: Option<egui::Id>,
    pub focus_pending: bool,
    pub input_rect: Option<egui::Rect>,
    /// Set by the explicit Paste range action; consumed by the shell.
    pub range_paste_requested: bool,
    pub selection: TableSelection,
    size_edit: Option<SizeEdit>,
    /// A message for the status bar.
    pub notice: Option<String>,
    pub range_drag_start: Option<(usize, usize)>,
    pub last_fill: Option<(usize, usize, usize, usize, usize)>,
    pub horizontal_offset: f32,
    pub vertical_offset: f32,
    pub decimal_places: Option<u8>,
    pub decimal_separator: DecimalSeparator,
    pub formula_input: String,
    pub value_input: String,
    pub value_input_id: Option<egui::Id>,
    pub value_expanded: bool,
    pub formula_input_id: Option<egui::Id>,
    pub formula_message: Option<String>,
    /// Set by a double-click on a read-only cell; the shell opens the edit dialog.
    pub cell_edit_request: Option<(usize, usize, String)>,
    pub freeze_top_row: bool,
    pub freeze_left_column: bool,
    pub table_clipboard: Option<TableClipboard>,
    pub clipboard_formats: Option<Vec<Vec<Option<crate::workbook_edit::CellFormat>>>>,
    pub formulas: std::collections::BTreeMap<(usize, usize, usize), String>,
    pub highlights: CellHighlights,
    pub paste_highlight: Option<(usize, usize, usize, usize, usize)>,
    pub paste_highlight_hold_click: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellAction {
    CopyRow,
    CopyColumn,
    Paste,
    InsertRow,
    InsertColumn,
    Clear,
    Color([u8; 3]),
    ClearColor,
}

pub type CellHighlights = std::collections::BTreeMap<(usize, usize, usize), [u8; 3]>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TableClipboard {
    Row(Vec<String>),
    Column(Vec<String>),
    Range(Vec<Vec<String>>),
}

/// The size field while a number is typed into it.
struct SizeEdit {
    field: egui::Id,
    shown: u16,
    sheet: usize,
    cell: Option<(usize, usize)>,
    selection: TableSelection,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TableSelection {
    pub row: Option<usize>,
    pub column: Option<usize>,
    pub range_start: Option<(usize, usize)>,
    pub range_end: Option<(usize, usize)>,
}

impl SpreadsheetDocument {
    pub fn from_sheets(sheets: Vec<SpreadsheetModel>) -> Self {
        Self {
            sheets,
            decimal_places: Some(2),
            ..Self::default()
        }
    }

    pub fn selected_sheet(&self) -> Option<&SpreadsheetModel> {
        self.sheets.get(self.selected_sheet)
    }

    pub fn sheet_names(&self) -> impl Iterator<Item = &str> {
        self.sheets.iter().map(|sheet| sheet.sheet_name.as_str())
    }

    pub fn is_dirty(&self) -> bool {
        self.editor
            .as_ref()
            .is_some_and(|e| e.is_dirty(&self.sheets))
    }

    /// Edits are explicit literal text, including a leading '='. No formulas run.
    pub fn set_cell_text(&mut self, row: usize, column: usize, value: String) {
        if self.editor.is_none() || row >= 1_048_576 || column >= 16_384 {
            return;
        }
        self.formulas.remove(&(self.selected_sheet, row, column));
        if let Some(editor) = self.editor.as_mut() {
            editor.formulas.remove(&(self.selected_sheet, row, column));
        }
        if let Some(sheet) = self.sheets.get_mut(self.selected_sheet) {
            if let Some(cell) = sheet
                .cells
                .iter_mut()
                .find(|c| c.row == row && c.column == column)
            {
                cell.value = value;
            } else {
                sheet
                    .cells
                    .push(crate::xlsx::SpreadsheetCell { row, column, value });
            }
            sheet.row_count = sheet.row_count.max(row + 1);
            sheet.column_count = sheet.column_count.max(column + 1);
        }
    }

    /// Paste a rectangular text range at the active cell. All limits are
    /// checked before the first mutation, so an oversized range changes nothing.
    pub fn paste_grid(
        &mut self,
        text: &str,
    ) -> Result<(usize, usize), crate::range_paste::RangePasteError> {
        use crate::range_paste::{parse_grid, RangePasteError};
        if self.editor.is_none() {
            return Err(RangePasteError::ReadOnly);
        }
        if self.selected_sheet().is_none() {
            return Err(RangePasteError::OutOfBounds);
        }
        let grid = parse_grid(text)?;
        let (row, column) = self.selected_cell.unwrap_or((0, 0));
        let end_row = row
            .checked_add(grid.rows)
            .ok_or(RangePasteError::OutOfBounds)?;
        let end_column = column
            .checked_add(grid.columns)
            .ok_or(RangePasteError::OutOfBounds)?;
        if end_row > 1_048_576 || end_column > 16_384 {
            return Err(RangePasteError::OutOfBounds);
        }
        for (row_offset, values) in grid.cells.iter().enumerate() {
            for (column_offset, value) in values.iter().enumerate() {
                let value = self.literal_input(value.clone());
                self.set_cell_text(row + row_offset, column + column_offset, value);
            }
        }
        self.paste_highlight = Some((
            self.selected_sheet,
            row,
            column,
            row + grid.rows.saturating_sub(1),
            column + grid.columns.saturating_sub(1),
        ));
        self.paste_highlight_hold_click = true;
        Ok((grid.rows, grid.columns))
    }

    pub fn take_cell_edit_request(&mut self) -> Option<(usize, usize, String)> {
        self.cell_edit_request.take()
    }

    pub fn take_range_paste_request(&mut self) -> bool {
        std::mem::take(&mut self.range_paste_requested)
    }

    pub fn set_formula_input(&mut self) {
        let (row, column) = self.selected_cell.unwrap_or((0, 0));
        if let Some(sheet) = self.selected_sheet() {
            self.formula_input = sheet.cell_value(row, column).to_owned();
        }
    }

    pub fn display_value(&self, row: usize, column: usize) -> String {
        let Some(sheet) = self.selected_sheet() else {
            return String::new();
        };
        format_display_value(
            sheet.cell_value(row, column),
            self.decimal_places,
            self.decimal_separator,
        )
    }

    pub fn apply_formula(&mut self) -> bool {
        let Some((row, column)) = self.selected_cell else {
            self.formula_message = Some(tr!("Выберите ячейку", "Select a cell").into());
            return false;
        };
        let Some(sheet) = self.selected_sheet() else {
            return false;
        };
        let expression = self.formula_input.clone();
        let result = crate::table_formula::evaluate(&expression, |reference| {
            crate::table_formula::parse_cell_reference(reference)
                .filter(|(row, column)| *row < sheet.row_count && *column < sheet.column_count)
                .map(|(row, column)| sheet.cell_value(row, column).to_owned())
        });
        match result {
            Ok(value) => {
                self.set_cell_text(
                    row,
                    column,
                    crate::table_formula::format_number(value, None),
                );
                self.formulas.insert(
                    (self.selected_sheet, row, column),
                    expression.trim().to_owned(),
                );
                if let Some(editor) = self.editor.as_mut() {
                    editor.formulas.insert(
                        (self.selected_sheet, row, column),
                        expression.trim().to_owned(),
                    );
                }
                self.formula_input = expression.trim().to_owned();
                self.formula_message = None;
                true
            }
            Err(error) => {
                use crate::table_formula::FormulaError;
                let reason = match error {
                    FormulaError::Empty => tfm!("пустое выражение", "empty expression"),
                    FormulaError::TooLong => {
                        tfm!("слишком длинное выражение", "expression is too long")
                    }
                    FormulaError::BadReference => {
                        tfm!("неверная ссылка на ячейку", "invalid cell reference")
                    }
                    FormulaError::BadNumber => tfm!(
                        "неверное число (используйте точку или запятую)",
                        "invalid number (use a dot or comma)"
                    ),
                    FormulaError::Unexpected => tfm!(
                        "неожиданный символ или оператор",
                        "unexpected character or operator"
                    ),
                    FormulaError::DivideByZero => tfm!("деление на ноль", "division by zero"),
                    FormulaError::NotFinite => {
                        tfm!("результат не является числом", "result is not finite")
                    }
                    FormulaError::NonNumericCell(reference) => tfm!(
                        "ячейка {} не содержит число",
                        "cell {} is not numeric",
                        reference
                    ),
                };
                self.formula_message = Some(tfm!(
                    "Формула не вычислена: {reason}",
                    "Formula not evaluated: {reason}"
                ));
                false
            }
        }
    }

    fn looks_like_formula(text: &str) -> bool {
        let text = text.trim();
        if text.starts_with('=') {
            return true;
        }
        let date_parts: Vec<&str> = text.split(['-', '.', '/']).collect();
        if date_parts.len() == 3
            && date_parts[0].len() == 4
            && date_parts
                .iter()
                .all(|part| part.chars().all(|c| c.is_ascii_digit()))
        {
            return false;
        }
        text.contains('+') || text.contains('*') || text.contains('/') || text.contains('-')
    }

    fn evaluate_cell_input(&self, row: usize, column: usize, text: &str) -> Option<String> {
        if !Self::looks_like_formula(text) {
            return None;
        }
        let sheet = self.selected_sheet()?;
        let result = crate::table_formula::evaluate(text, |reference| {
            crate::table_formula::parse_cell_reference(reference)
                .filter(|(row, column)| *row < sheet.row_count && *column < sheet.column_count)
                .map(|(row, column)| sheet.cell_value(row, column).to_owned())
        });
        let _ = (row, column);
        result
            .ok()
            .map(|value| crate::table_formula::format_number(value, None))
    }

    pub fn fill_range(
        &mut self,
        top: usize,
        left: usize,
        bottom: usize,
        right: usize,
        target: usize,
    ) -> bool {
        if self.editor.is_none() || (target >= top && target <= bottom) {
            return false;
        }
        let sources = {
            let Some(sheet) = self.sheets.get(self.selected_sheet) else {
                return false;
            };
            (left..=right)
                .map(|column| {
                    (
                        column,
                        (top..=bottom)
                            .map(|row| sheet.cell_value(row, column).to_owned())
                            .collect::<Vec<_>>(),
                    )
                })
                .collect::<Vec<_>>()
        };
        for (column, source) in sources {
            if source.is_empty() {
                continue;
            }
            let numbers = source
                .iter()
                .map(|value| value.trim().parse::<f64>().ok())
                .collect::<Option<Vec<_>>>()
                .filter(|values| values.len() >= 2);
            let step = numbers
                .as_ref()
                .map(|values| values[values.len() - 1] - values[values.len() - 2]);
            if target > bottom {
                for row in bottom + 1..=target {
                    let value = if let Some(step) = step {
                        let last = numbers.as_ref().unwrap().last().copied().unwrap_or(0.0);
                        format!("{}", last + step * (row - bottom) as f64)
                    } else {
                        source[source.len() - 1].clone()
                    };
                    self.set_cell_text(row, column, value);
                }
            } else {
                for row in target..top {
                    let value = if let Some(step) = step {
                        let first = numbers.as_ref().unwrap()[0];
                        format!("{}", first - step * (top - row) as f64)
                    } else {
                        source[0].clone()
                    };
                    self.set_cell_text(row, column, value);
                }
            }
        }
        true
    }

    pub fn copy_row(&mut self, row: usize) -> Option<String> {
        let sheet = self.selected_sheet()?;
        let values = (0..sheet.column_count.min(16_384))
            .map(|column| sheet.cell_value(row, column).to_owned())
            .collect::<Vec<_>>();
        self.clipboard_formats = Some(vec![(0..values.len())
            .map(|column| {
                self.formats
                    .get(&(self.selected_sheet, row, column))
                    .copied()
            })
            .collect()]);
        self.table_clipboard = Some(TableClipboard::Row(values.clone()));
        Some(values.join("\t"))
    }

    pub fn copy_column(&mut self, column: usize) -> Option<String> {
        let sheet = self.selected_sheet()?;
        let values = (0..sheet.row_count.min(10_000))
            .map(|row| sheet.cell_value(row, column).to_owned())
            .collect::<Vec<_>>();
        self.clipboard_formats = Some(
            values
                .iter()
                .enumerate()
                .map(|(row, _)| {
                    vec![self
                        .formats
                        .get(&(self.selected_sheet, row, column))
                        .copied()]
                })
                .collect(),
        );
        self.table_clipboard = Some(TableClipboard::Column(values.clone()));
        Some(values.join("\n"))
    }

    pub fn copy_selected_range(&mut self) -> Option<String> {
        let start = self.selection.range_start?;
        let end = self.selection.range_end?;
        let sheet = self.selected_sheet()?;
        let top = start.0.min(end.0);
        let bottom = start.0.max(end.0);
        let left = start.1.min(end.1);
        let right = start.1.max(end.1);
        let values = (top..=bottom)
            .map(|row| {
                (left..=right)
                    .map(|column| sheet.cell_value(row, column).to_owned())
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        self.clipboard_formats = Some(
            (top..=bottom)
                .map(|row| {
                    (left..=right)
                        .map(|column| {
                            self.formats
                                .get(&(self.selected_sheet, row, column))
                                .copied()
                        })
                        .collect()
                })
                .collect(),
        );
        self.table_clipboard = Some(TableClipboard::Range(values.clone()));
        Some(
            values
                .iter()
                .map(|row| row.join("\t"))
                .collect::<Vec<_>>()
                .join("\n"),
        )
    }

    pub fn copy_selected_row_or_column(&mut self) -> Option<String> {
        let (row, column) = self
            .selection
            .row
            .map(|row| {
                (
                    row,
                    self.selected_cell.map(|(_, column)| column).unwrap_or(0),
                )
            })
            .or_else(|| {
                self.selection
                    .column
                    .map(|column| (self.selected_cell.map(|(row, _)| row).unwrap_or(0), column))
            })
            .or(self.selected_cell)?;
        let sheet = self.selected_sheet()?;
        let (clipboard, text) = if self.selection.row.is_some() || self.selection.column.is_none() {
            let values = (0..sheet.column_count.min(16_384))
                .map(|column| sheet.cell_value(row, column).to_owned())
                .collect::<Vec<_>>();
            (TableClipboard::Row(values.clone()), values.join("\t"))
        } else {
            let values = (0..sheet.row_count.min(10_000))
                .map(|row| sheet.cell_value(row, column).to_owned())
                .collect::<Vec<_>>();
            (TableClipboard::Column(values.clone()), values.join("\n"))
        };
        self.clipboard_formats = match &clipboard {
            TableClipboard::Row(values) => Some(vec![(0..values.len())
                .map(|column| {
                    self.formats
                        .get(&(self.selected_sheet, row, column))
                        .copied()
                })
                .collect()]),
            TableClipboard::Column(values) => Some(
                values
                    .iter()
                    .enumerate()
                    .map(|(row, _)| {
                        vec![self
                            .formats
                            .get(&(self.selected_sheet, row, column))
                            .copied()]
                    })
                    .collect(),
            ),
            TableClipboard::Range(_) => None,
        };
        self.table_clipboard = Some(clipboard);
        Some(text)
    }

    /// Re-reads the active cell into the toolbar fields. Undo/redo replaces the
    /// sheet under the expanded value window, which would otherwise keep the
    /// pre-undo text.
    pub fn refresh_active_inputs(&mut self) {
        let Some((row, column)) = self.selected_cell else {
            return;
        };
        let value = self
            .selected_sheet()
            .map(|sheet| {
                format_display_value(
                    sheet.cell_value(row, column),
                    self.decimal_places,
                    self.decimal_separator,
                )
            })
            .unwrap_or_default();
        let formula = self
            .formulas
            .get(&(self.selected_sheet, row, column))
            .cloned()
            .unwrap_or_default();
        self.value_input = value;
        self.formula_input = formula;
    }

    pub fn paste_selected_row_or_column(&mut self) -> bool {
        if self.editor.is_none() {
            return false;
        }
        let Some(clipboard) = self.table_clipboard.clone() else {
            return false;
        };
        let formats = self.clipboard_formats.clone();
        let (row, column) = self
            .selection
            .row
            .map(|row| {
                (
                    row,
                    self.selected_cell.map(|(_, column)| column).unwrap_or(0),
                )
            })
            .or_else(|| {
                self.selection
                    .column
                    .map(|column| (self.selected_cell.map(|(row, _)| row).unwrap_or(0), column))
            })
            .or(self.selected_cell)
            .unwrap_or((0, 0));
        let (highlight_rows, highlight_columns) = match &clipboard {
            TableClipboard::Row(values) => (0, values.len().saturating_sub(1)),
            TableClipboard::Column(values) => (values.len().saturating_sub(1), 0),
            TableClipboard::Range(rows) => (
                rows.len().saturating_sub(1),
                rows.first().map(Vec::len).unwrap_or(0).saturating_sub(1),
            ),
        };
        match clipboard {
            TableClipboard::Row(values) => {
                for (offset, value) in values.into_iter().enumerate() {
                    if offset >= 16_384 {
                        break;
                    }
                    self.set_cell_text(row, offset, value);
                    if let Some(format) = formats
                        .as_ref()
                        .and_then(|rows| rows.first())
                        .and_then(|row| row.get(offset))
                    {
                        self.apply_clipboard_format(row, offset, *format);
                    }
                }
            }
            TableClipboard::Column(values) => {
                for (offset, value) in values.into_iter().enumerate() {
                    if offset >= 1_048_576 {
                        break;
                    }
                    self.set_cell_text(offset, column, value);
                    if let Some(format) = formats
                        .as_ref()
                        .and_then(|rows| rows.get(offset))
                        .and_then(|row| row.first())
                    {
                        self.apply_clipboard_format(offset, column, *format);
                    }
                }
            }
            TableClipboard::Range(rows) => {
                for (row_offset, values) in rows.into_iter().enumerate() {
                    for (column_offset, value) in values.into_iter().enumerate() {
                        self.set_cell_text(row + row_offset, column + column_offset, value);
                        if let Some(format) = formats
                            .as_ref()
                            .and_then(|rows| rows.get(row_offset))
                            .and_then(|row| row.get(column_offset))
                        {
                            self.apply_clipboard_format(
                                row + row_offset,
                                column + column_offset,
                                *format,
                            );
                        }
                    }
                }
            }
        }
        self.paste_highlight = Some((
            self.selected_sheet,
            row,
            column,
            row + highlight_rows,
            column + highlight_columns,
        ));
        self.paste_highlight_hold_click = true;
        true
    }

    pub fn set_cell_fill(&mut self, row: usize, column: usize, fill: Option<[u8; 3]>) -> bool {
        if self.editor.is_none() {
            return false;
        }
        let key = (self.selected_sheet, row, column);
        let mut format = self
            .editor
            .as_ref()
            .and_then(|editor| editor.formats.get(&key))
            .copied()
            .unwrap_or_default();
        format.fill = fill;
        self.editor.as_mut().unwrap().formats.insert(key, format);
        self.formats.insert(key, format);
        if let Some(fill) = fill {
            self.highlights.insert(key, fill);
        } else {
            self.highlights.remove(&key);
        }
        true
    }

    /// Every selected cell: a row, a column, a range or the active cell.
    fn selected_cells(&self) -> Vec<(usize, usize)> {
        // More than a workbook may be saved with.
        const MAX_SELECTED_CELLS: usize = 500_000;
        let Some(sheet) = self.selected_sheet() else {
            return Vec::new();
        };
        let (rows, columns) = if let Some(row) = self.selection.row {
            (row..row + 1, 0..sheet.column_count.clamp(1, 16_384))
        } else if let Some(column) = self.selection.column {
            (0..sheet.row_count.clamp(1, 10_000), column..column + 1)
        } else if let (Some(start), Some(end)) =
            (self.selection.range_start, self.selection.range_end)
        {
            (
                start.0.min(end.0)..start.0.max(end.0) + 1,
                start.1.min(end.1)..start.1.max(end.1) + 1,
            )
        } else if let Some((row, column)) = self.selected_cell {
            (row..row + 1, column..column + 1)
        } else {
            return Vec::new();
        };
        rows.flat_map(|row| columns.clone().map(move |column| (row, column)))
            .take(MAX_SELECTED_CELLS)
            .collect()
    }

    pub fn select_all(&mut self) {
        let Some(sheet) = self.selected_sheet() else {
            return;
        };
        let end = (
            sheet.row_count.saturating_sub(1),
            sheet.column_count.saturating_sub(1),
        );
        self.selected_cell = (end == (0, 0)).then_some((0, 0));
        self.selection = TableSelection {
            range_start: Some((0, 0)),
            range_end: Some(end),
            ..Default::default()
        };
        self.focus_pending = false;
    }

    /// Change the look of the selected cells. Values and formulas stay.
    fn format_selection(&mut self, change: impl Fn(&mut crate::workbook_edit::CellFormat)) -> bool {
        let cells = self.selected_cells();
        if self.editor.is_none() || cells.is_empty() {
            return false;
        }
        let mut sample = crate::workbook_edit::CellFormat::default();
        change(&mut sample);
        if sample != Default::default() && !self.can_keep_formats(&cells) {
            self.notice = Some(
                tr!(
                    "Выделено слишком много ячеек: книга сохраняет до 250 000 заполненных или оформленных",
                    "Too many cells selected: a workbook keeps up to 250,000 filled or formatted ones"
                )
                .into(),
            );
            return false;
        }
        let Some(editor) = self.editor.as_mut() else {
            return false;
        };
        for (row, column) in cells {
            let key = (self.selected_sheet, row, column);
            let mut format = editor.formats.get(&key).copied().unwrap_or_default();
            change(&mut format);
            editor.formats.insert(key, format);
            self.formats.insert(key, format);
            match format.fill {
                Some(fill) => self.highlights.insert(key, fill),
                None => self.highlights.remove(&key),
            };
        }
        true
    }

    /// A click on another cell takes the focus after the size field was drawn;
    /// the number typed until then belongs to the cells selected before.
    fn finish_size_edit(&mut self, ui: &egui::Ui, edit: SizeEdit) -> bool {
        let typed = ui.data_mut(|data| data.remove_temp::<String>(edit.field));
        let size = typed.and_then(|text| text.trim().parse::<u16>().ok());
        let Some(size) = size.map(|size| size.clamp(6, 72)) else {
            return false;
        };
        let escaped = ui.input(|input| input.key_pressed(egui::Key::Escape));
        if escaped || size == edit.shown || self.selected_sheet != edit.sheet {
            return false;
        }
        let current = (self.selected_cell, self.selection);
        (self.selected_cell, self.selection) = (edit.cell, edit.selection);
        let changed = self.format_selection(|cell| cell.size = size);
        (self.selected_cell, self.selection) = current;
        changed
    }

    /// Whether the workbook can still be saved with formats in these cells.
    fn can_keep_formats(&self, cells: &[(usize, usize)]) -> bool {
        let limit = crate::workbook_edit::MAX_CELLS;
        let filled: usize = self.sheets.iter().map(|sheet| sheet.cells.len()).sum();
        if filled + self.formats.len() + cells.len() <= limit {
            return true;
        }
        let mut kept: std::collections::HashSet<_> = self.formats.keys().copied().collect();
        for (index, sheet) in self.sheets.iter().enumerate() {
            kept.extend(
                sheet
                    .cells
                    .iter()
                    .map(|cell| (index, cell.row, cell.column)),
            );
        }
        let selected = cells
            .iter()
            .map(|cell| (self.selected_sheet, cell.0, cell.1));
        kept.extend(selected);
        kept.len() <= limit
    }

    pub fn set_selection_fill(&mut self, fill: Option<[u8; 3]>) -> bool {
        self.format_selection(|format| format.fill = fill)
    }

    /// Store the numbers of an imported text table the way typed ones are.
    pub fn read_decimal_numbers(&mut self) {
        let mut sheets = std::mem::take(&mut self.sheets);
        for cell in sheets.iter_mut().flat_map(|sheet| &mut sheet.cells) {
            cell.value = self.literal_input(std::mem::take(&mut cell.value));
        }
        self.sheets = sheets;
    }

    /// Text typed by the user as it is stored. With a decimal comma, "2,5" is
    /// the number 2.5; left as typed, Excel would get text.
    fn literal_input(&self, text: String) -> String {
        if self.decimal_separator != DecimalSeparator::Comma {
            return text;
        }
        let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
        match text.trim().trim_start_matches('-').split_once(',') {
            Some((whole, fraction)) if digits(whole) && digits(fraction) => {
                text.trim().replace(',', ".")
            }
            _ => text,
        }
    }

    fn apply_clipboard_format(
        &mut self,
        row: usize,
        column: usize,
        format: Option<crate::workbook_edit::CellFormat>,
    ) {
        let key = (self.selected_sheet, row, column);
        let format = format.unwrap_or_default();
        self.formats.insert(key, format);
        if let Some(editor) = self.editor.as_mut() {
            editor.formats.insert(key, format);
        }
    }

    pub fn clear_active_cell(&mut self) -> bool {
        let Some((row, column)) = self.selected_cell else {
            return false;
        };
        if self.editor.is_none() {
            return false;
        }
        self.set_cell_text(row, column, String::new());
        true
    }

    pub fn clear_selected_range(&mut self) -> bool {
        if self.editor.is_none() {
            return false;
        }
        let Some(start) = self.selection.range_start else {
            return false;
        };
        let Some(end) = self.selection.range_end else {
            return false;
        };
        let (top, bottom) = (start.0.min(end.0), start.0.max(end.0));
        let (left, right) = (start.1.min(end.1), start.1.max(end.1));
        let sheet_index = self.selected_sheet;
        let inside = |row: usize, column: usize| {
            (top..=bottom).contains(&row) && (left..=right).contains(&column)
        };
        if let Some(sheet) = self.sheets.get_mut(sheet_index) {
            sheet.cells.retain(|cell| !inside(cell.row, cell.column));
        }
        let keep = |key: &(usize, usize, usize)| key.0 != sheet_index || !inside(key.1, key.2);
        self.formulas.retain(|key, _| keep(key));
        if let Some(editor) = self.editor.as_mut() {
            editor.formulas.retain(|key, _| keep(key));
        }
        true
    }

    /// Insert an empty row above the selected one.
    pub fn insert_row_after_selected(&mut self) -> bool {
        let row = self
            .selection
            .row
            .or_else(|| self.selected_cell.map(|(row, _)| row))
            .unwrap_or(0);
        self.insert_line(Some(row), None)
    }

    /// Insert an empty column to the left of the selected one.
    pub fn insert_column_after_selected(&mut self) -> bool {
        let column = self
            .selection
            .column
            .or_else(|| self.selected_cell.map(|(_, column)| column))
            .unwrap_or(0);
        self.insert_line(None, Some(column))
    }

    /// Shift values, formulas and formats behind a new row or column.
    fn insert_line(&mut self, row: Option<usize>, column: Option<usize>) -> bool {
        let sheet_index = self.selected_sheet;
        let (Some(editor), Some(sheet)) = (self.editor.as_mut(), self.sheets.get_mut(sheet_index))
        else {
            return false;
        };
        let shifted = |value: usize, line: Option<usize>| {
            value + usize::from(line.is_some_and(|line| value >= line))
        };
        for cell in &mut sheet.cells {
            cell.row = shifted(cell.row, row);
            cell.column = shifted(cell.column, column);
        }
        let grown = |count: usize, line: Option<usize>, limit: usize| {
            (count + usize::from(line.is_some())).min(limit)
        };
        sheet.row_count = grown(sheet.row_count, row, 1_048_576);
        sheet.column_count = grown(sheet.column_count, column, 16_384);
        let move_key = |key: (usize, usize, usize)| {
            if key.0 == sheet_index {
                (key.0, shifted(key.1, row), shifted(key.2, column))
            } else {
                key
            }
        };
        self.formulas = std::mem::take(&mut self.formulas)
            .into_iter()
            .map(|(key, formula)| {
                let formula = if key.0 == sheet_index {
                    crate::table_formula::shift_references(
                        &formula,
                        row.map_or(0, |row| row + 1),
                        isize::from(row.is_some()),
                        column.map_or(0, |column| column + 1),
                        isize::from(column.is_some()),
                    )
                } else {
                    formula
                };
                (move_key(key), formula)
            })
            .collect();
        editor.formulas = self.formulas.clone();
        for formats in [&mut self.formats, &mut editor.formats] {
            *formats = std::mem::take(formats)
                .into_iter()
                .map(|(key, format)| (move_key(key), format))
                .collect();
        }
        self.highlights = std::mem::take(&mut self.highlights)
            .into_iter()
            .map(|(key, color)| (move_key(key), color))
            .collect();
        // A paste highlight is screen state, but it must follow the shifted
        // cells or it would colour the wrong place after an insert.
        if let Some((sheet, top, left, bottom, right)) = self.paste_highlight {
            let (_, top, left) = move_key((sheet, top, left));
            let (_, bottom, right) = move_key((sheet, bottom, right));
            self.paste_highlight = Some((sheet, top, left, bottom, right));
        }
        true
    }

    pub fn delete_selected_row_or_column(&mut self) -> bool {
        let row = self.selection.row;
        let column = self.selection.column;
        if row.is_none() && column.is_none() {
            return false;
        }
        // Removing a row/column invalidates the pasted-block rectangle.
        self.paste_highlight = None;
        let Some(sheet) = self.sheets.get_mut(self.selected_sheet) else {
            return false;
        };
        let before = (sheet.cells.len(), self.formats.len(), self.formulas.len());
        sheet
            .cells
            .retain(|cell| !(row == Some(cell.row) || column == Some(cell.column)));
        let cells = sheet.cells.len();
        let sheet_index = self.selected_sheet;
        let keep = |key: &(usize, usize, usize)| {
            key.0 != sheet_index || !(row == Some(key.1) || column == Some(key.2))
        };
        self.highlights.retain(|key, _| keep(key));
        self.formats.retain(|key, _| keep(key));
        self.formulas.retain(|key, _| keep(key));
        if let Some(editor) = self.editor.as_mut() {
            editor.formats.retain(|key, _| keep(key));
            editor.formulas.retain(|key, _| keep(key));
        }
        // A row holding only a fill counts too, or it could not be undone.
        before != (cells, self.formats.len(), self.formulas.len())
    }

    /// Top left cell of the selection, or A1.
    fn first_selected_cell(&self) -> (usize, usize) {
        let selection = &self.selection;
        match (selection.range_start, selection.range_end) {
            _ if selection.row.is_some() || selection.column.is_some() => {
                (selection.row.unwrap_or(0), selection.column.unwrap_or(0))
            }
            (Some(start), Some(end)) => (start.0.min(end.0), start.1.min(end.1)),
            _ => self.selected_cell.unwrap_or((0, 0)),
        }
    }

    pub fn show_editor(&mut self, ui: &mut egui::Ui, _generation: u64) -> bool {
        if self.editor.is_none() {
            return false;
        }
        let (row, column) = self.first_selected_cell();
        let mut changed = false;

        // Editing row: compact; no repeated labels, no full-width controls.
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(format!("{}{}", column_name(column), row + 1))
                    .monospace()
                    .strong(),
            )
            .on_hover_text(tr!("Активная ячейка", "Active cell"));
            if let (Some(start), Some(end)) = (self.selection.range_start, self.selection.range_end)
            {
                if start != end {
                    let top = start.0.min(end.0);
                    let bottom = start.0.max(end.0);
                    let left = start.1.min(end.1);
                    let right = start.1.max(end.1);
                    ui.label(
                        egui::RichText::new(format!(
                            "{}{}:{}{}",
                            column_name(left),
                            top + 1,
                            column_name(right),
                            bottom + 1
                        ))
                        .monospace()
                        .color(egui::Color32::from_rgb(0x2B, 0x5F, 0x8A)),
                    )
                    .on_hover_text(tr!("Выделенный диапазон", "Selected range"));
                }
            }
            // The first selected cell shows its format; changes go to all of them.
            let (format_row, format_column) = self.first_selected_cell();
            let key = (self.selected_sheet, row, column);
            let format_key = (self.selected_sheet, format_row, format_column);
            let mut format = self.formats.get(&format_key).copied().unwrap_or_default();
            let shown = format.size;
            let input = ui
                .add_sized(
                    [44.0, 20.0],
                    egui::DragValue::new(&mut format.size)
                        .range(6..=72)
                        .update_while_editing(false),
                )
                .on_hover_text(tr!(
                    "Кегль выделенных ячеек, пт",
                    "Font size of selected cells, pt"
                ));
            // The field also reports every typed digit as a change of its text.
            if input.changed() && format.size != shown {
                changed |= self.format_selection(|cell| cell.size = format.size);
            }
            if input.has_focus() {
                self.size_edit = Some(SizeEdit {
                    field: input.id,
                    shown,
                    sheet: self.selected_sheet,
                    cell: self.selected_cell,
                    selection: self.selection,
                });
            } else if let Some(edit) = self.size_edit.take().filter(|_| !input.changed()) {
                changed |= self.finish_size_edit(ui, edit);
            }
            if ui
                .add(egui::Checkbox::without_text(&mut format.bold))
                .on_hover_text(tr!("Жирный", "Bold"))
                .changed()
            {
                changed |= self.format_selection(|cell| cell.bold = format.bold);
            }

            if let Some((selected_row, selected_column)) = self.selected_cell {
                let value_id = egui::Id::new((
                    "workbook-value-input",
                    self.selected_sheet,
                    selected_row,
                    selected_column,
                ));
                // The field selects its whole text on focus; an opaque selection
                // wash would hide the value, so use the same translucent tint as
                // the in-cell editor.
                let response = ui
                    .scope(|ui| {
                        ui.visuals_mut().selection.bg_fill =
                            egui::Color32::from_rgba_unmultiplied(190, 220, 250, 110);
                        ui.add(
                            egui::TextEdit::singleline(&mut self.value_input)
                                .id(value_id)
                                .desired_width(300.0)
                                .text_color(egui::Color32::from_rgb(48, 52, 56))
                                .hint_text(
                                    egui::RichText::new(tr!("Значение ячейки", "Cell value"))
                                        .color(egui::Color32::from_gray(135)),
                                )
                                .char_limit(32767),
                        )
                    })
                    .inner;
                self.value_input_id = Some(response.id);
                if response.gained_focus() {
                    let mut state = egui::text_edit::TextEditState::load(ui.ctx(), response.id)
                        .unwrap_or_default();
                    let end = self.value_input.chars().count();
                    state
                        .cursor
                        .set_char_range(Some(egui::text::CCursorRange::two(
                            egui::text::CCursor::new(0),
                            egui::text::CCursor::new(end),
                        )));
                    state.store(ui.ctx(), response.id);
                }
                if response.changed() {
                    let value = self.literal_input(self.value_input.clone());
                    self.set_cell_text(selected_row, selected_column, value);
                    changed = true;
                }
                if ui
                    .small_button("⤢")
                    .on_hover_text(tr!("Развернуть поле значения", "Expand cell value"))
                    .clicked()
                {
                    self.value_expanded = true;
                }
            }

            let formula_id = egui::Id::new("workbook-formula-input");
            let formula_focused = ui.memory(|memory| memory.has_focus(formula_id));
            if !formula_focused
                && !self.formulas.contains_key(&key)
                && !self.formula_input.starts_with('=')
            {
                self.formula_input.clear();
            }
            let formula_enter_before = ui.memory(|memory| memory.has_focus(formula_id))
                && ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
            let formula = ui.add(
                egui::TextEdit::singleline(&mut self.formula_input)
                    .id_salt(formula_id)
                    .desired_width(190.0)
                    .hint_text(egui::RichText::new("=A1+B1").color(egui::Color32::from_gray(135))),
            );
            let formula = if let Some(message) = self.formula_message.clone() {
                formula.on_hover_text(message)
            } else {
                formula
            };
            self.formula_input_id = Some(formula.id);
            if formula.gained_focus() {
                formula.request_focus();
            }
            let formula_enter_after =
                formula.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
            if formula_enter_before || formula_enter_after {
                changed |= self.apply_formula();
            }
            if ui
                .small_button("=")
                .on_hover_text(tr!(
                    "Вычислить формулу; Enter в поле формулы тоже вычисляет",
                    "Evaluate formula; Enter in the formula field also evaluates"
                ))
                .clicked()
            {
                changed |= self.apply_formula();
            }
            egui::ComboBox::from_id_salt("workbook-decimals")
                .selected_text(match self.decimal_places {
                    Some(value) => value.to_string(),
                    None => tr!("Авто", "Auto").to_owned(),
                })
                .width(58.0)
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.decimal_places, None, tr!("Авто", "Auto"));
                    for value in 0..=6_u8 {
                        ui.selectable_value(
                            &mut self.decimal_places,
                            Some(value),
                            value.to_string(),
                        );
                    }
                })
                .response
                .on_hover_text(tr!("Знаков после запятой", "Decimal places"));
        });

        // Actions row: grouped menus keep the toolbar one line.
        ui.horizontal(|ui| {
            ui.menu_button(tr!("Строка", "Row"), |ui| {
                if ui.button(tr!("Добавить выше", "Insert above")).clicked() {
                    changed |= self.insert_row_after_selected();
                    ui.close();
                }
                if ui
                    .button(tr!("Копировать", "Copy"))
                    .on_hover_text(tr!("Скопировать строку", "Copy row"))
                    .clicked()
                {
                    if let Some(text) = self.copy_row(self.selection.row.unwrap_or(row)) {
                        ui.ctx().copy_text(text);
                    }
                    ui.close();
                }
                if ui
                    .add_enabled(
                        self.table_clipboard.is_some(),
                        egui::Button::new(tr!("Вставить", "Paste")),
                    )
                    .clicked()
                {
                    changed |= self.paste_selected_row_or_column();
                    ui.close();
                }
                ui.separator();
                ui.checkbox(
                    &mut self.freeze_top_row,
                    tr!("Закрепить верхнюю строку", "Freeze top row"),
                );
            });
            ui.menu_button(tr!("Столбец", "Column"), |ui| {
                if ui.button(tr!("Добавить левее", "Insert left")).clicked() {
                    changed |= self.insert_column_after_selected();
                    ui.close();
                }
                if ui
                    .button(tr!("Копировать", "Copy"))
                    .on_hover_text(tr!("Скопировать столбец", "Copy column"))
                    .clicked()
                {
                    if let Some(text) = self.copy_column(self.selection.column.unwrap_or(column)) {
                        ui.ctx().copy_text(text);
                    }
                    ui.close();
                }
                if ui
                    .add_enabled(
                        self.table_clipboard.is_some(),
                        egui::Button::new(tr!("Вставить", "Paste")),
                    )
                    .clicked()
                {
                    changed |= self.paste_selected_row_or_column();
                    ui.close();
                }
                ui.separator();
                ui.checkbox(
                    &mut self.freeze_left_column,
                    tr!("Закрепить левый столбец", "Freeze left column"),
                );
            });
            ui.menu_button(tr!("Буфер", "Clipboard"), |ui| {
                if ui.button(tr!("Копировать строку", "Copy row")).clicked() {
                    if let Some(text) = self.copy_row(self.selection.row.unwrap_or(row)) {
                        ui.ctx().copy_text(text);
                    }
                    ui.close();
                }
                if ui
                    .button(tr!("Копировать столбец", "Copy column"))
                    .clicked()
                {
                    if let Some(text) = self.copy_column(self.selection.column.unwrap_or(column)) {
                        ui.ctx().copy_text(text);
                    }
                    ui.close();
                }
                if ui
                    .button(tr!("Копировать диапазон", "Copy range"))
                    .clicked()
                {
                    if let Some(text) = self.copy_selected_range() {
                        ui.ctx().copy_text(text);
                    }
                    ui.close();
                }
                ui.separator();
                if ui
                    .add_enabled(
                        self.table_clipboard.is_some(),
                        egui::Button::new(tr!("Вставить", "Paste")),
                    )
                    .clicked()
                {
                    changed |= self.paste_selected_row_or_column();
                    ui.close();
                }
            });
            ui.menu_button(tr!("Цвет", "Colour"), |ui| {
                for (label, color) in [
                    (tr!("Жёлтый", "Yellow"), [255, 235, 150]),
                    (tr!("Зелёный", "Green"), [190, 235, 190]),
                    (tr!("Голубой", "Blue"), [190, 225, 245]),
                    (tr!("Розовый", "Pink"), [248, 200, 210]),
                ] {
                    if ui.button(label).clicked() {
                        changed |= self.set_selection_fill(Some(color));
                        ui.close();
                    }
                }
                if ui.button(tr!("Без цвета", "No colour")).clicked() {
                    changed |= self.set_selection_fill(None);
                    ui.close();
                }
            });
            ui.separator();
            if ui
                .add(egui::Button::new("◀"))
                .on_hover_text(tr!("Сдвинуть таблицу влево", "Move table left"))
                .clicked()
            {
                self.horizontal_offset = (self.horizontal_offset - 160.0).max(0.0);
            }
            if ui
                .add(egui::Button::new("▶"))
                .on_hover_text(tr!("Сдвинуть таблицу вправо", "Move table right"))
                .clicked()
            {
                self.horizontal_offset += 160.0;
            }
        });

        if self.value_expanded {
            let mut open = true;
            let mut apply = false;
            let mut cancel = false;
            egui::Window::new(tr!("Значение ячейки", "Cell value"))
                .open(&mut open)
                .collapsible(false)
                .resizable(true)
                .default_width(560.0)
                .show(ui.ctx(), |ui| {
                    ui.add(
                        egui::TextEdit::multiline(&mut self.value_input)
                            .desired_width(f32::INFINITY)
                            .desired_rows(10),
                    );
                    ui.horizontal(|ui| {
                        if ui.button(tr!("Применить", "Apply")).clicked() {
                            apply = true;
                        }
                        if ui.button(tr!("Отмена", "Cancel")).clicked() {
                            cancel = true;
                        }
                    });
                });
            if apply {
                let (row, column) = self.selected_cell.unwrap_or((0, 0));
                let value = self.literal_input(self.value_input.clone());
                self.set_cell_text(row, column, value);
                changed = true;
                open = false;
            } else if cancel {
                if let Some(sheet) = self.selected_sheet() {
                    let (row, column) = self.selected_cell.unwrap_or((0, 0));
                    self.value_input = sheet.cell_value(row, column).to_owned();
                }
                open = false;
            }
            self.value_expanded = open;
        }

        changed
    }

    pub fn show_grid(
        &mut self,
        ui: &mut egui::Ui,
        zoom: f32,
        search: &SearchView<'_>,
        generation: u64,
    ) -> bool {
        let mut edit = InlineEdit {
            generation,
            sheet: self.selected_sheet,
            focus: self.focus_pending,
            horizontal_offset: self.horizontal_offset,
            vertical_offset: self.vertical_offset,
            range_drag_start: self.range_drag_start,
            last_fill: self.last_fill,
            ..Default::default()
        };
        let clear_active = edit.clear_cell_selection;
        if clear_active {
            self.selected_cell = None;
            self.selection.range_start = None;
            self.selection.range_end = None;
            self.focus_pending = false;
        }
        let paste_click_inside = ui.input(|input| input.pointer.any_click())
            && ui
                .input(|input| input.pointer.interact_pos())
                .is_some_and(|pos| ui.max_rect().contains(pos));
        if self.paste_highlight.is_some() && paste_click_inside {
            if self.paste_highlight_hold_click {
                self.paste_highlight_hold_click = false;
            } else {
                self.paste_highlight = None;
            }
        } else if !paste_click_inside {
            self.paste_highlight_hold_click = false;
        }
        let Some(sheet) = self.selected_sheet() else {
            return false;
        };
        let mut table_selection = self.selection;
        let selected = render_cells(
            ui,
            sheet,
            self.selected_cell,
            zoom,
            search,
            Some(&mut edit),
            Some(&mut table_selection),
        );
        self.selection = table_selection;
        if let (Some(start), Some(pointer)) = (
            edit.range_drag_start,
            ui.input(|input| input.pointer.interact_pos()),
        ) {
            if let Some((row, column, _)) = edit
                .cell_rects
                .iter()
                .find(|(_, _, rect)| rect.contains(pointer))
                .map(|(row, column, rect)| (*row, *column, *rect))
            {
                self.selection.range_start = Some(start);
                self.selection.range_end = Some((row, column));
                self.selection.row = None;
                self.selection.column = None;
            }
            if ui.input(|input| input.pointer.primary_released()) {
                edit.range_drag_start = None;
            }
        }
        self.range_drag_start = edit.range_drag_start;
        self.last_fill = edit.last_fill;
        if let Some(target) = edit.window {
            self.preview_anchor = Some(target);
            // The active cell would otherwise stretch the sheet to itself.
            self.selected_cell = None;
            self.vertical_offset = 0.0;
            self.horizontal_offset = 0.0;
            ui.ctx().request_repaint();
        }
        let range_has_more_than_one_cell =
            match (self.selection.range_start, self.selection.range_end) {
                (Some(start), Some(end)) => start != end,
                _ => false,
            };
        if range_has_more_than_one_cell {
            // Only transfer focus away from the spreadsheet cell editor that
            // was active when the range appeared. Surrendering an arbitrary
            // focused widget every frame made the search field unfocusable.
            if let Some(input_id) = edit.input_id {
                if ui.memory(|memory| memory.has_focus(input_id)) {
                    ui.memory_mut(|memory| memory.surrender_focus(input_id));
                }
            }
            self.focus_pending = false;
        }
        if self.selection.row.is_some() || self.selection.column.is_some() {
            self.selected_cell = None;
            self.selection.range_start = None;
            self.selection.range_end = None;
            self.focus_pending = false;
        }
        if let Some(table_rect) = edit.table_rect {
            let clicked_outside = ui.input(|input| input.pointer.any_click())
                && ui
                    .input(|input| input.pointer.interact_pos())
                    .is_some_and(|pos| !table_rect.contains(pos) && ui.max_rect().contains(pos));
            if clicked_outside {
                self.selected_cell = None;
                self.selection.row = None;
                self.selection.column = None;
                self.selection.range_start = None;
                self.selection.range_end = None;
                self.focus_pending = false;
            }
        }
        self.horizontal_offset = edit.horizontal_offset;
        self.vertical_offset = edit.vertical_offset;
        self.input_id = edit.input_id;
        self.input_rect = edit.input_rect;
        if edit.focus_used {
            self.focus_pending = false;
        }
        let inline_edited = !edit.changes.is_empty();
        let mut changed = inline_edited;
        let submit = edit.submit;
        let mut submitted_applied = false;
        for (row, column, text) in edit.changes {
            let is_submit = submit
                .as_ref()
                .is_some_and(|(submit_row, submit_column, _)| {
                    *submit_row == row && *submit_column == column
                });
            let value = if is_submit {
                submitted_applied = true;
                let formula = Self::looks_like_formula(&text);
                let source = text.clone();
                let value = self.evaluate_cell_input(row, column, &text).unwrap_or(text);
                if formula {
                    self.formulas
                        .insert((self.selected_sheet, row, column), source);
                }
                value
            } else {
                text
            };
            let value = self.literal_input(value);
            self.set_cell_text(row, column, value);
        }
        if inline_edited {
            if let Some((row, column)) = self.selected_cell {
                self.value_input = self
                    .selected_sheet()
                    .map(|sheet| {
                        format_display_value(
                            sheet.cell_value(row, column),
                            self.decimal_places,
                            self.decimal_separator,
                        )
                    })
                    .unwrap_or_default();
                self.formula_input = self
                    .formulas
                    .get(&(self.selected_sheet, row, column))
                    .cloned()
                    .unwrap_or_default();
            }
        }
        if let Some((row, column, text)) = submit {
            if !submitted_applied {
                if let Some(value) = self.evaluate_cell_input(row, column, &text) {
                    self.set_cell_text(row, column, value);
                    if Self::looks_like_formula(&text) {
                        self.formulas
                            .insert((self.selected_sheet, row, column), text.clone());
                    }
                    changed = true;
                }
            }
        }
        if let Some((top, left, bottom, right, target)) = edit.fill {
            if edit.fill_release {
                changed |= self.fill_range(top, left, bottom, right, target);
            }
        }
        if let Some(cell) = edit.navigate.or(selected) {
            if self.selected_cell != Some(cell) {
                self.selected_cell = Some(cell);
                self.focus_pending = self.editor.is_some();
                self.formula_input = self
                    .formulas
                    .get(&(self.selected_sheet, cell.0, cell.1))
                    .cloned()
                    .unwrap_or_default();
                self.value_input = self
                    .selected_sheet()
                    .map(|sheet| {
                        format_display_value(
                            sheet.cell_value(cell.0, cell.1),
                            self.decimal_places,
                            self.decimal_separator,
                        )
                    })
                    .unwrap_or_default();
                if edit.navigate.is_some() {
                    self.preview_anchor = Some(cell);
                }
                ui.ctx().request_repaint();
            }
        }
        if range_has_more_than_one_cell {
            self.selected_cell = None;
        }
        if let (Some((row, column)), Some(action)) = (edit.context_cell, edit.context_action) {
            self.selected_cell = Some((row, column));
            match action {
                CellAction::CopyRow => {
                    if let Some(text) = self.copy_row(row) {
                        ui.ctx().copy_text(text);
                    }
                }
                CellAction::CopyColumn => {
                    if let Some(text) = self.copy_column(column) {
                        ui.ctx().copy_text(text);
                    }
                }
                CellAction::Paste => {
                    changed |= self.paste_selected_row_or_column();
                }
                CellAction::InsertRow => {
                    self.selection.row = Some(row);
                    changed |= self.insert_row_after_selected();
                }
                CellAction::InsertColumn => {
                    self.selection.column = Some(column);
                    changed |= self.insert_column_after_selected();
                }
                CellAction::Clear => {
                    changed |= self.clear_active_cell();
                }
                CellAction::Color(color) => {
                    changed |= self.set_selection_fill(Some(color));
                }
                CellAction::ClearColor => {
                    changed |= self.set_selection_fill(None);
                }
            }
        }
        if let Some((row, column)) = edit.dialog {
            if let Some(sheet) = self.selected_sheet() {
                self.cell_edit_request =
                    Some((row, column, sheet.cell_value(row, column).to_owned()));
            }
        }
        if self.selection.row.is_some() || self.selection.column.is_some() {
            self.selected_cell = None;
            self.selection.range_start = None;
            self.selection.range_end = None;
            self.focus_pending = false;
        }
        changed
    }
}

#[derive(Default)]
struct InlineEdit {
    generation: u64,
    sheet: usize,
    focus: bool,
    focus_used: bool,
    input_id: Option<egui::Id>,
    input_rect: Option<egui::Rect>,
    changes: Vec<(usize, usize, String)>,
    navigate: Option<(usize, usize)>,
    horizontal_offset: f32,
    vertical_offset: f32,
    fill: Option<(usize, usize, usize, usize, usize)>,
    fill_release: bool,
    submit: Option<(usize, usize, String)>,
    clear_cell_selection: bool,
    table_rect: Option<egui::Rect>,
    dialog: Option<(usize, usize)>,
    context_cell: Option<(usize, usize)>,
    context_action: Option<CellAction>,
    cell_rects: Vec<(usize, usize, egui::Rect)>,
    range_drag_start: Option<(usize, usize)>,
    last_fill: Option<(usize, usize, usize, usize, usize)>,
    /// Another part of a large sheet to show.
    window: Option<(usize, usize)>,
}

/// The grid draws a limited window. These buttons move it over a larger sheet;
/// returns the cell the new window is centred on.
fn show_window_controls(
    ui: &mut egui::Ui,
    rows: (&std::ops::Range<usize>, usize),
    columns: (&std::ops::Range<usize>, usize),
) -> Option<(usize, usize)> {
    let centre = |range: &std::ops::Range<usize>| range.start + range.len() / 2;
    let mut target = None;
    if rows.0.len() >= rows.1 && columns.0.len() >= columns.1 {
        return None;
    }
    ui.horizontal(|ui| {
        let mut axis = |range: &std::ops::Range<usize>, total: usize, label: String| {
            if range.len() >= total {
                return None;
            }
            let mut start = None;
            let back = egui::Button::new("◀").small();
            if ui.add_enabled(range.start > 0, back).clicked() {
                start = Some(range.start.saturating_sub(range.len()));
            }
            ui.label(egui::RichText::new(label).color(egui::Color32::DARK_GRAY));
            let forward = egui::Button::new("▶").small();
            if ui.add_enabled(range.end < total, forward).clicked() {
                start = Some((range.start + range.len()).min(total - range.len()));
            }
            start.map(|start| start + range.len() / 2)
        };
        let row = axis(
            rows.0,
            rows.1,
            tfm!(
                "Строки {}–{} из {}",
                "Rows {}–{} of {}",
                rows.0.start + 1,
                rows.0.end,
                rows.1
            ),
        );
        let column = axis(
            columns.0,
            columns.1,
            tfm!(
                "Столбцы {}–{} из {}",
                "Columns {}–{} of {}",
                column_name(columns.0.start),
                column_name(columns.0.end.saturating_sub(1)),
                columns.1
            ),
        );
        if row.is_some() || column.is_some() {
            target = Some((
                row.unwrap_or_else(|| centre(rows.0)),
                column.unwrap_or_else(|| centre(columns.0)),
            ));
        }
    });
    target
}

pub fn column_name(mut column: usize) -> String {
    column += 1;
    let mut name = String::new();
    while column > 0 {
        let remainder = (column - 1) % 26;
        name.insert(0, (b'A' + remainder as u8) as char);
        column = (column - 1) / 26;
    }
    name
}

fn highlighted_cell_text(text: &str, query: &str, size: f32) -> egui::WidgetText {
    let ranges = crate::search::ranges(text, query, 256);
    if ranges.is_empty() {
        return egui::RichText::new(text)
            .size(size)
            .color(egui::Color32::from_rgb(48, 52, 56))
            .into();
    }
    let font = egui::FontId::proportional(size);
    let normal = egui::TextFormat {
        font_id: font.clone(),
        color: egui::Color32::from_rgb(48, 52, 56),
        ..Default::default()
    };
    let hit = egui::TextFormat {
        font_id: font,
        color: egui::Color32::from_rgb(48, 52, 56),
        background: egui::Color32::from_rgb(255, 226, 120),
        ..Default::default()
    };
    let mut job = egui::text::LayoutJob::default();
    let mut cursor = 0;
    for range in ranges {
        if range.start > cursor {
            job.append(&text[cursor..range.start], 0.0, normal.clone());
        }
        if range.end > range.start {
            job.append(&text[range.start..range.end], 0.0, hit.clone());
        }
        cursor = cursor.max(range.end);
    }
    if cursor < text.len() {
        job.append(&text[cursor..], 0.0, normal);
    }
    egui::WidgetText::LayoutJob(job.into())
}

/// The stored value as the user edits it. An unfinished number such as "2,"
/// must stay as typed, so only a complete decimal gets the chosen separator.
fn editing_text(value: &str, separator: DecimalSeparator) -> String {
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    match value.trim_start_matches('-').split_once('.') {
        Some((whole, fraction))
            if separator == DecimalSeparator::Comma && digits(whole) && digits(fraction) =>
        {
            value.replace('.', ",")
        }
        _ => value.to_owned(),
    }
}

fn format_display_value(value: &str, decimals: Option<u8>, separator: DecimalSeparator) -> String {
    let normalized = value.trim().replace(',', ".");
    let Some(number) = normalized.parse::<f64>().ok().filter(|n| n.is_finite()) else {
        return value.to_owned();
    };
    let formatted = crate::table_formula::format_number(number, decimals);
    match separator {
        DecimalSeparator::Comma => formatted.replace('.', ","),
        DecimalSeparator::Dot => formatted,
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_frozen_panes(
    ui: &egui::Ui,
    sheet: &SpreadsheetModel,
    viewport: egui::Rect,
    offset: egui::Vec2,
    columns: &std::ops::Range<usize>,
    rows: &std::ops::Range<usize>,
    column_widths: &[f32],
    zoom: f32,
    search: &SearchView<'_>,
) {
    if !search.freeze_top_row && !search.freeze_left_column {
        return;
    }
    let painter = ui.painter().with_clip_rect(viewport);
    let row_header = 32.0 * zoom;
    let header_height = 26.0 * zoom;
    let row_height = 22.0 * zoom;
    let spacing = 2.0 * zoom;
    let text = egui::Color32::from_rgb(37, 35, 31);
    let muted = egui::Color32::from_rgb(105, 99, 91);
    let border = egui::Color32::from_gray(205);
    let background = egui::Color32::from_rgb(245, 242, 235);
    let font = egui::FontId::proportional(12.0 * zoom);
    let small = egui::FontId::proportional(10.5 * zoom);

    if search.freeze_left_column && offset.x > 0.5 {
        let first_width = column_widths.first().copied().unwrap_or(90.0 * zoom);
        let left_rect = egui::Rect::from_min_max(
            viewport.left_top(),
            egui::pos2(
                (viewport.left() + row_header + first_width + spacing).min(viewport.right()),
                viewport.bottom(),
            ),
        );
        painter.rect_filled(left_rect, 0.0, background);
        painter.line_segment(
            [left_rect.right_top(), left_rect.right_bottom()],
            egui::Stroke::new(1.0_f32, border),
        );
        for (index, row) in rows.clone().enumerate() {
            let y = viewport.top() - offset.y
                + header_height
                + row_height * index as f32
                + row_height / 2.0;
            if y < viewport.top() - row_height || y > viewport.bottom() + row_height {
                continue;
            }
            painter.text(
                egui::pos2(viewport.left() + row_header / 2.0, y),
                egui::Align2::CENTER_CENTER,
                (row + 1).to_string(),
                small.clone(),
                muted,
            );
            painter.text(
                egui::pos2(viewport.left() + row_header + first_width / 2.0, y),
                egui::Align2::CENTER_CENTER,
                format_display_value(
                    sheet.cell_value(row, columns.start),
                    search.decimals,
                    search.decimal_separator,
                )
                .chars()
                .take(20)
                .collect::<String>(),
                font.clone(),
                text,
            );
        }
    }

    if search.freeze_top_row && offset.y > 0.5 {
        let top_rect = egui::Rect::from_min_max(
            viewport.left_top(),
            egui::pos2(
                viewport.right(),
                (viewport.top() + header_height + row_height + spacing).min(viewport.bottom()),
            ),
        );
        painter.rect_filled(top_rect, 0.0, background);
        painter.line_segment(
            [top_rect.left_bottom(), top_rect.right_bottom()],
            egui::Stroke::new(1.0_f32, border),
        );
        let mut x = viewport.left() - offset.x + row_header + spacing;
        for (index, column) in columns.clone().enumerate() {
            let width = column_widths.get(index).copied().unwrap_or(90.0 * zoom);
            if x + width > viewport.left() && x < viewport.right() {
                painter.text(
                    egui::pos2(x + width / 2.0, viewport.top() + header_height / 2.0),
                    egui::Align2::CENTER_CENTER,
                    column_name(column),
                    font.clone(),
                    text,
                );
                painter.text(
                    egui::pos2(
                        x + width / 2.0,
                        viewport.top() + header_height + row_height / 2.0,
                    ),
                    egui::Align2::CENTER_CENTER,
                    format_display_value(
                        sheet.cell_value(rows.start, column),
                        search.decimals,
                        search.decimal_separator,
                    )
                    .chars()
                    .take(20)
                    .collect::<String>(),
                    font.clone(),
                    text,
                );
            }
            x += width + spacing;
        }
        // Keep the top-left corner readable when both panes are frozen.
        painter.rect_filled(
            egui::Rect::from_min_max(
                viewport.left_top(),
                egui::pos2(
                    viewport.left() + row_header,
                    viewport.top() + header_height + row_height,
                ),
            ),
            0.0,
            background,
        );
        painter.text(
            egui::pos2(
                viewport.left() + row_header / 2.0,
                viewport.top() + header_height + row_height / 2.0,
            ),
            egui::Align2::CENTER_CENTER,
            (rows.start + 1).to_string(),
            small,
            muted,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn preview_fill_value(
    sheet: &SpreadsheetModel,
    top: usize,
    left: usize,
    bottom: usize,
    right: usize,
    target: usize,
    row: usize,
    column: usize,
) -> Option<String> {
    if column < left || column > right || row <= bottom && row >= top {
        return None;
    }
    if target > bottom && (row <= bottom || row > target) {
        return None;
    }
    if target < top && (row >= top || row < target) {
        return None;
    }
    let source = (top..=bottom)
        .map(|row| sheet.cell_value(row, column).to_owned())
        .collect::<Vec<_>>();
    if source.is_empty() {
        return None;
    }
    let numbers = source
        .iter()
        .map(|value| value.trim().parse::<f64>().ok())
        .collect::<Option<Vec<_>>>()
        .filter(|values| values.len() >= 2);
    let step = numbers
        .as_ref()
        .map(|values| values[values.len() - 1] - values[values.len() - 2]);
    if target > bottom {
        if let Some(step) = step {
            let last = numbers.as_ref().unwrap().last().copied().unwrap_or(0.0);
            Some(format!("{}", last + step * (row - bottom) as f64))
        } else {
            source.last().cloned()
        }
    } else if let Some(step) = step {
        let first = numbers.as_ref().unwrap()[0];
        Some(format!("{}", first - step * (top - row) as f64))
    } else {
        source.first().cloned()
    }
}

/// Values of the cells on screen. One pass over the sheet instead of a search
/// through all of it for each visible cell.
type VisibleCells<'a> = std::collections::HashMap<(usize, usize), &'a str>;

fn visible_cells<'a>(
    sheet: &'a SpreadsheetModel,
    columns: &std::ops::Range<usize>,
    rows: &std::ops::Range<usize>,
) -> VisibleCells<'a> {
    let mut visible = VisibleCells::new();
    for cell in &sheet.cells {
        if rows.contains(&cell.row) && columns.contains(&cell.column) {
            visible
                .entry((cell.row, cell.column))
                .or_insert(cell.value.as_str());
        }
    }
    visible
}

fn column_widths(
    visible: &VisibleCells<'_>,
    columns: std::ops::Range<usize>,
    zoom: f32,
) -> Vec<f32> {
    let mut longest = vec![0; columns.len()];
    for ((_, column), value) in visible {
        let length = &mut longest[column - columns.start];
        *length = value.chars().count().max(*length);
    }
    longest
        .into_iter()
        .map(|length| (length as f32 * 7.5 + 20.0).clamp(90.0, 260.0) * zoom)
        .collect()
}

pub fn render(
    ui: &mut egui::Ui,
    sheet: &SpreadsheetModel,
    active_cell: Option<(usize, usize)>,
    zoom: f32,
) -> Option<(usize, usize)> {
    render_search(ui, sheet, active_cell, zoom, &SearchView::default())
}

#[derive(Default)]
pub struct SearchView<'a> {
    pub query: &'a str,
    pub target: Option<(usize, usize)>,
    pub anchor: Option<(usize, usize)>,
    pub scroll: bool,
    pub formats: Option<(
        &'a std::collections::BTreeMap<
            crate::workbook_edit::CellKey,
            crate::workbook_edit::CellFormat,
        >,
        usize,
    )>,
    pub editable: bool,
    pub decimals: Option<u8>,
    pub freeze_top_row: bool,
    pub freeze_left_column: bool,
    pub highlights: Option<&'a CellHighlights>,
    pub paste_highlight: Option<(usize, usize, usize, usize)>,
    pub decimal_separator: DecimalSeparator,
}

fn preview_range(
    total: usize,
    minimum: usize,
    limit: usize,
    target: Option<usize>,
) -> std::ops::Range<usize> {
    let total = total.max(minimum);
    let count = total.min(limit);
    let start = target
        .filter(|target| *target >= limit)
        .map(|target| {
            target
                .min(total - 1)
                .saturating_sub(count / 2)
                .min(total - count)
        })
        .unwrap_or(0);
    start..start + count
}

pub fn render_search(
    ui: &mut egui::Ui,
    sheet: &SpreadsheetModel,
    active_cell: Option<(usize, usize)>,
    zoom: f32,
    search: &SearchView<'_>,
) -> Option<(usize, usize)> {
    render_cells(ui, sheet, active_cell, zoom, search, None, None)
}

fn render_cells(
    ui: &mut egui::Ui,
    sheet: &SpreadsheetModel,
    active_cell: Option<(usize, usize)>,
    zoom: f32,
    search: &SearchView<'_>,
    mut edit: Option<&mut InlineEdit>,
    mut selection: Option<&mut TableSelection>,
) -> Option<(usize, usize)> {
    const MAX_PREVIEW_COLUMNS: usize = 26;
    const MAX_PREVIEW_ROWS: usize = 200;
    let zoom = zoom.clamp(0.5, 4.0);
    let body_size = 14.0 * zoom;
    let small_size = 12.0 * zoom;
    let minimum_columns = ((ui.available_width() / (90.0 * zoom)).floor() as usize)
        .clamp(8, 12)
        .min(MAX_PREVIEW_COLUMNS);
    let columns = preview_range(
        sheet
            .column_count
            .max(active_cell.map(|(_, c)| c + 1).unwrap_or(0)),
        minimum_columns,
        MAX_PREVIEW_COLUMNS,
        search.anchor.map(|(_, column)| column),
    );
    let rows = preview_range(
        sheet
            .row_count
            .max(active_cell.map(|(r, _)| r + 1).unwrap_or(0)),
        16,
        MAX_PREVIEW_ROWS,
        search.anchor.map(|(row, _)| row),
    );
    let visible = visible_cells(sheet, &columns, &rows);
    let value_at = |row: usize, column: usize| visible.get(&(row, column)).copied().unwrap_or("");
    let column_widths = column_widths(&visible, columns.clone(), zoom);
    let mut selected = None;

    egui::Frame::NONE
        .fill(egui::Color32::WHITE)
        .inner_margin(16.0 * zoom)
        .show(ui, |ui| {
            ui.label(
                egui::RichText::new(&sheet.sheet_name)
                    .size(22.0 * zoom)
                    .color(egui::Color32::BLACK),
            );
            if let Some(edit) = edit.as_mut() {
                edit.window = show_window_controls(
                    ui,
                    (&rows, sheet.row_count),
                    (&columns, sheet.column_count),
                );
            }
            ui.add_space(6.0 * zoom);
            if let Some(edit) = edit.as_mut() {
                let pointer_over_table = ui.rect_contains_pointer(ui.max_rect());
                let shift_wheel = pointer_over_table && ui.input(|input| input.modifiers.shift);
                if shift_wheel {
                    let delta = ui.input_mut(|input| {
                        let delta = input.raw_scroll_delta + input.smooth_scroll_delta;
                        input.raw_scroll_delta = egui::Vec2::ZERO;
                        input.smooth_scroll_delta = egui::Vec2::ZERO;
                        delta
                    });
                    if delta != egui::Vec2::ZERO {
                        edit.horizontal_offset =
                            (edit.horizontal_offset + delta.y + delta.x).clamp(0.0, 5_000.0);
                    }
                } else if pointer_over_table {
                    // Trackpads send horizontal scrolling in the x component.
                    let delta_x = ui.input_mut(|input| {
                        let delta = input.raw_scroll_delta.x + input.smooth_scroll_delta.x;
                        if delta != 0.0 {
                            input.raw_scroll_delta.x = 0.0;
                            input.smooth_scroll_delta.x = 0.0;
                        }
                        delta
                    });
                    if delta_x != 0.0 {
                        edit.horizontal_offset =
                            (edit.horizontal_offset + delta_x).clamp(0.0, 5_000.0);
                    }
                }
            }
            let scroll_offset = edit
                .as_ref()
                .map(|edit| edit.horizontal_offset)
                .unwrap_or(0.0);
            // Make the native scroll handles visible against the pale table:
            // the default light-grey handle otherwise blends into the frame.
            ui.style_mut().spacing.scroll.bar_width = 11.0;
            ui.style_mut().visuals.widgets.inactive.bg_fill =
                egui::Color32::from_rgb(92, 92, 92);
            ui.style_mut().visuals.widgets.hovered.bg_fill =
                egui::Color32::from_rgb(55, 55, 55);
            ui.style_mut().visuals.widgets.active.bg_fill =
                egui::Color32::from_rgb(35, 35, 35);
            let scroll_output = egui::ScrollArea::both()
                .id_salt(("spreadsheet-cells", &sheet.sheet_name, rows.start, columns.start))
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                .horizontal_scroll_offset(scroll_offset)
                .show(ui, |ui| {
                    egui::Grid::new("spreadsheet-grid")
                        .spacing([2.0, 2.0])
                        .show(ui, |ui| {
                            // Headers live inside the same Grid and ScrollArea as
                            // the cells, so letters and row numbers move together
                            // with the table and stay centered over their cells.
                            let corner = egui::Frame::NONE
                                .fill(egui::Color32::from_rgb(245, 242, 235))
                                .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_gray(205)))
                                .show(ui, |ui| {
                                    ui.set_min_size(egui::vec2(32.0 * zoom, 26.0 * zoom));
                                });
                            let _ = corner;
                            for (column, width) in columns.clone().zip(&column_widths) {
                                let selected_column = selection
                                    .as_ref()
                                    .is_some_and(|selection| selection.column == Some(column));
                                let header = egui::Frame::NONE
                                    .fill(egui::Color32::from_rgb(245, 242, 235))
                                    .stroke(egui::Stroke::new(
                                        if selected_column { 1.5_f32 } else { 1.0_f32 },
                                        if selected_column {
                                            egui::Color32::from_rgb(55, 125, 190)
                                        } else {
                                            egui::Color32::from_gray(205)
                                        },
                                    ))
                                    .show(ui, |ui| {
                                        ui.set_min_size(egui::vec2(*width, 26.0 * zoom));
                                        ui.allocate_ui_with_layout(
                                            egui::vec2(*width, 26.0 * zoom),
                                            egui::Layout::centered_and_justified(egui::Direction::LeftToRight),
                                            |ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        egui::RichText::new(column_name(column))
                                                            .strong()
                                                            .size(body_size)
                                                            .color(egui::Color32::BLACK),
                                                    )
                                                    .sense(egui::Sense::click()),
                                                )
                                            },
                                        )
                                        .inner
                                    })
                                    .inner;
                                let header = header
                                    .on_hover_cursor(egui::CursorIcon::ResizeVertical)
                                    .on_hover_text(tr!("Выделить столбец", "Select column"));
                                if header.clicked() {
                                    if let Some(edit) = edit.as_deref_mut() {
                                        edit.clear_cell_selection = true;
                                    }
                                    if let Some(focused) = ui.memory(|memory| memory.focused()) {
                                        ui.memory_mut(|memory| memory.surrender_focus(focused));
                                    }
                                    if let Some(selection) = selection.as_deref_mut() {
                                        if ui.input(|input| input.modifiers.shift)
                                            && selection.column.is_some()
                                        {
                                            let first = selection.column.unwrap().min(column);
                                            let last = selection.column.unwrap().max(column);
                                            selection.range_start = Some((
                                                0,
                                                first,
                                            ));
                                            selection.range_end = Some((
                                                sheet.row_count.saturating_sub(1),
                                                last,
                                            ));
                                            selection.row = None;
                                            selection.column = None;
                                        } else {
                                            selection.column = Some(column);
                                            selection.row = None;
                                            selection.range_start = None;
                                            selection.range_end = None;
                                        }
                                    }
                                }
                            }
                            ui.end_row();
                            for row in rows.clone() {
                                let selected_row = selection.as_ref().is_some_and(|selection| selection.row == Some(row));
                                let response = egui::Frame::NONE
                                    .fill(egui::Color32::from_rgb(245, 242, 235))
                                    .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_gray(205)))
                                    .show(ui, |ui| {
                                        ui.set_min_size(egui::vec2(32.0 * zoom, 22.0 * zoom));
                                        ui.allocate_ui_with_layout(
                                            egui::vec2(32.0 * zoom, 22.0 * zoom),
                                            egui::Layout::centered_and_justified(egui::Direction::LeftToRight),
                                            |ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        egui::RichText::new((row + 1).to_string())
                                                            .size(small_size)
                                                            .color(if selected_row { egui::Color32::from_rgb(0x6B, 0x42, 0x1C) } else { egui::Color32::DARK_GRAY }),
                                                    )
                                                    .sense(egui::Sense::click()),
                                                )
                                            },
                                        )
                                        .inner
                                    })
                                    .inner
                                    .on_hover_cursor(egui::CursorIcon::ResizeHorizontal)
                                    .on_hover_text(tr!("Выделить строку", "Select row"));
                                if response.clicked() {
                                    if let Some(focused) = ui.memory(|memory| memory.focused()) {
                                        ui.memory_mut(|memory| memory.surrender_focus(focused));
                                    }
                                    if let Some(edit) = edit.as_deref_mut() {
                                        edit.clear_cell_selection = true;
                                    }
                                    if let Some(selection) = selection.as_deref_mut() {
                                        if ui.input(|input| input.modifiers.shift)
                                            && selection.row.is_some()
                                        {
                                            let first = selection.row.unwrap().min(row);
                                            let last = selection.row.unwrap().max(row);
                                            selection.range_start = Some((
                                                first,
                                                0,
                                            ));
                                            selection.range_end = Some((
                                                last,
                                                sheet.column_count.saturating_sub(1),
                                            ));
                                            selection.row = None;
                                            selection.column = None;
                                        } else {
                                            selection.row = Some(row);
                                            selection.column = None;
                                            selection.range_start = None;
                                            selection.range_end = None;
                                        }
                                    }
                                }
                                for (column, width) in columns.clone().zip(&column_widths) {
                                    let format = search.formats.and_then(|(formats,sheet)| formats.get(&(sheet,row,column))).copied().unwrap_or_default();
                                    let fill_state = edit.as_ref().and_then(|edit| edit.fill);
                                    let cell_value = fill_state
                                        .and_then(|(top, left, bottom, right, target)| {
                                            preview_fill_value(sheet, top, left, bottom, right, target, row, column)
                                        })
                                        .unwrap_or_else(|| value_at(row, column).to_owned());
                                    let is_active = active_cell == Some((row, column));
                                    let display_text = format_display_value(
                                        &cell_value,
                                        search.decimals,
                                        search.decimal_separator,
                                    );
                                    let mut value: egui::WidgetText = if is_active {
                                        egui::RichText::new(display_text)
                                            .size(format.size as f32 * zoom)
                                            .color(egui::Color32::from_rgb(48, 52, 56))
                                            .into()
                                    } else {
                                        highlighted_cell_text(
                                            &display_text,
                                            search.query,
                                            format.size as f32 * zoom,
                                        )
                                    };
                                    if format.bold || is_active {
                                        value = value.strong();
                                    }
                                    let is_target = search.target == Some((row, column));
                                    let is_match = !crate::search::ranges(value_at(row, column), search.query, 1).is_empty();
                                    let selected_by_table = selection.as_ref().is_some_and(|selection| {
                                        selection.row == Some(row) || selection.column == Some(column)
                                    });
                                    let selected_by_range = selection.as_ref().is_some_and(|selection| {
                                        match (selection.range_start, selection.range_end) {
                                            (Some((r1, c1)), Some((r2, c2))) => {
                                                row >= r1.min(r2)
                                                    && row <= r1.max(r2)
                                                    && column >= c1.min(c2)
                                                    && column <= c1.max(c2)
                                            }
                                            _ => false,
                                        }
                                    });
                                    let fill_anchor = selection
                                        .as_ref()
                                        .and_then(|selection| match (
                                            selection.range_start,
                                            selection.range_end,
                                        ) {
                                            (Some(start), Some(end)) => Some((
                                                start.0.max(end.0),
                                                start.1.max(end.1),
                                            )),
                                            _ => None,
                                        })
                                        .or(active_cell);
                                    let is_fill_anchor = fill_anchor == Some((row, column));
                                    let fill_preview = edit.as_ref().and_then(|edit| edit.fill).is_some_and(
                                        |(top, left, bottom, right, target)| {
                                            column >= left
                                                && column <= right
                                                && if target > bottom {
                                                    row > bottom && row <= target
                                                } else {
                                                    row >= target && row < top
                                                }
                                        },
                                    );
                                    let response = egui::Frame::NONE
                                        .fill(if is_target {
                                            egui::Color32::from_rgb(255, 214, 120)
                                        } else if search.paste_highlight.is_some_and(|(r1, c1, r2, c2)| {
                                            row >= r1.min(r2)
                                                && row <= r1.max(r2)
                                                && column >= c1.min(c2)
                                                && column <= c1.max(c2)
                                        }) {
                                            egui::Color32::from_rgb(198, 239, 206)
                                        } else if let Some(color) = format.fill {
                                            // A chosen fill must be visible immediately while
                                            // the cells are still selected.
                                            egui::Color32::from_rgb(color[0], color[1], color[2])
                                        } else if selected_by_table {
                                            // A selected row/column must read as selected even where
                                            // cells carry their own fill: tint that fill instead of
                                            // leaving the row partly unhighlighted.
                                            match format.fill {
                                                Some(fill) => egui::Color32::from_rgb(
                                                    ((fill[0] as u16 * 2 + 184) / 3) as u8,
                                                    ((fill[1] as u16 * 2 + 216) / 3) as u8,
                                                    ((fill[2] as u16 * 2 + 246) / 3) as u8,
                                                ),
                                                None => egui::Color32::from_rgb(184, 216, 246),
                                            }
                                        } else if let Some(color) = search
                                            .highlights
                                            .and_then(|colors| colors.get(&(search.formats.map(|(_, sheet)| sheet).unwrap_or(0), row, column)))
                                            .copied()
                                        {
                                            egui::Color32::from_rgb(color[0], color[1], color[2])
                                        } else if is_active {
                                            // The active cell stays white even when it is also a
                                            // one-cell range selection; a chosen fill still wins.
                                            egui::Color32::WHITE
                                        } else if selected_by_range {
                                            egui::Color32::from_rgb(174, 210, 247)
                                        } else if fill_preview {
                                            egui::Color32::from_rgb(220, 236, 250)
                                        } else if is_match {
                                            egui::Color32::from_rgb(255, 244, 185)
                                        } else {
                                            egui::Color32::from_gray(250)
                                        })
                                        .stroke(egui::Stroke::new(
                                            if is_active { 2.0_f32 } else if selected_by_range { 1.5_f32 } else { 1.0_f32 },
                                            if is_active || selected_by_range {
                                                egui::Color32::from_rgb(55, 125, 190)
                                            } else {
                                                egui::Color32::from_gray(205)
                                            },
                                        ))
                                        .show(ui, |ui| {
                                            ui.set_min_width(*width);
                                            if is_active && search.editable {
                                                if let Some(edit) = edit.as_deref_mut() {
                                                    let id = egui::Id::new(("workbook-inline",edit.generation,edit.sheet,row,column));
                                                    if edit.focus && ui.is_enabled() {
                                                        ui.memory_mut(|m|m.request_focus(id));
                                                        edit.focus_used = true;
                                                    }
                                                    let original_text=value_at(row,column).to_owned();
                                                    // Rounding is for display only: editing starts from
                                                    // the stored value.
                                                    let mut text = if ui.memory(|m| m.has_focus(id)) {
                                                        editing_text(&original_text, search.decimal_separator)
                                                    } else {
                                                        format_display_value(&original_text, search.decimals, search.decimal_separator)
                                                    };
                                                    if ui.memory(|m|m.has_focus(id)) {
                                                        let reverse = ui.input(|i|i.modifiers.shift);
                                                        let modifiers = if reverse { egui::Modifiers::SHIFT } else { egui::Modifiers::NONE };
                                                        if ui.input_mut(|i|i.consume_key(modifiers,egui::Key::Tab)) {
                                                            edit.navigate = Some((row,if reverse {column.saturating_sub(1)} else {(column+1).min(16383)}));
                                                        } else if ui.input_mut(|i|i.consume_key(modifiers,egui::Key::Enter)) {
                                                            edit.navigate = Some((if reverse {row.saturating_sub(1)} else {(row+1).min(1_048_575)},column));
                                                            edit.submit = Some((row,column,if response.changed() {text.clone()} else {original_text.clone()}));
                                                        }
                                                    }
                                                    ui.visuals_mut().extreme_bg_color = format
                                                        .fill
                                                        .map(|color| egui::Color32::from_rgb(color[0], color[1], color[2]))
                                                        .unwrap_or(egui::Color32::WHITE);
                                                    ui.visuals_mut().text_cursor.stroke = egui::Stroke::new(2.0_f32,egui::Color32::BLACK);
                                                    // egui paints the selection rectangle over the glyphs. An
                                                    // opaque light fill washed the text out, so the tint is
                                                    // translucent and the characters stay dark.
                                                    ui.visuals_mut().selection.bg_fill = egui::Color32::from_rgba_unmultiplied(190, 220, 250, 110);
                                                    ui.visuals_mut().selection.stroke = egui::Stroke::new(1.0_f32,egui::Color32::BLACK);
                                                    let inner_width=*width-8.0*zoom;
                                                    let inner_height=(format.size as f32*1.5).max(18.0)*zoom;
                                                    let output=ui.allocate_ui_with_layout(
                                                        egui::vec2(inner_width,inner_height),
                                                        egui::Layout::top_down(egui::Align::Min),
                                                        |ui| {
                                                            ui.set_width(inner_width);
                                                            egui::TextEdit::singleline(&mut text).id(id)
                                                                .font(egui::FontId::proportional(format.size as f32*zoom))
                                                                .text_color(egui::Color32::from_rgb(48, 52, 56))
                                                                .desired_width(inner_width)
                                                                .char_limit(32767)
                                                                .show(ui)
                                                        },
                                                    ).inner;
                                                    if output.response.double_clicked() {
                                                        if let Some(pointer)=output.response.interact_pointer_pos() {
                                                            let cursor=output.galley.cursor_from_pos(pointer-output.galley_pos);
                                                            let (start,end)=crate::text_document::TextDocument::unicode_word_range(&text,cursor.index);
                                                            let mut state=output.state.clone();
                                                            state.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                                                                egui::text::CCursor::new(start),
                                                                egui::text::CCursor::new(end),
                                                            )));
                                                            state.store(ui.ctx(),id);
                                                        }
                                                    }
                                                    let response=output.response;
                                                    edit.input_id=Some(id);
                                                    edit.input_rect=Some(response.rect);
                                                    if response.gained_focus() {
                                                        let mut state = egui::text_edit::TextEditState::load(ui.ctx(), id)
                                                            .unwrap_or_default();
                                                        let end = text.chars().count();
                                                        state.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                                                            egui::text::CCursor::new(0),
                                                            egui::text::CCursor::new(end),
                                                        )));
                                                        state.store(ui.ctx(), id);
                                                    }
                                                    if response.changed() {edit.changes.push((row,column,text));}
                                                    return response;
                                                }
                                            }
                                            let response = ui.add_sized(
                                                [*width - 8.0 * zoom, (format.size as f32 * 1.5).max(18.0) * zoom],
                                                egui::Label::new(
                                                    value,
                                                )
                                                .truncate()
                                                .sense(egui::Sense::click_and_drag()),
                                            );
                                            if let Some(edit) = edit.as_ref().filter(|_|search.editable) {
                                                let id = egui::Id::new(("workbook-inline",edit.generation,edit.sheet,row,column));
                                                ui.interact(response.rect,id,egui::Sense::click_and_drag())
                                            } else {response}
                                        })
                                        .inner;
                                    if let Some(edit) = edit.as_deref_mut() {
                                        edit.cell_rects.push((row, column, response.rect));
                                        if response.drag_started() {
                                            edit.range_drag_start = Some((row, column));
                                            selected = Some((row, column));
                                        }
                                    }
                                    if is_fill_anchor && search.editable && !selected_by_table {
                                        if let Some(edit) = edit.as_deref_mut() {
                                            let handle_rect = egui::Rect::from_center_size(
                                                response.rect.right_bottom() + egui::vec2(-3.0, -3.0),
                                                egui::vec2(14.0, 14.0),
                                            );
                                            let handle = ui
                                                .interact(
                                                    handle_rect,
                                                    egui::Id::new(("workbook-fill", edit.generation, row, column)),
                                                    egui::Sense::drag(),
                                                )
                                                .on_hover_cursor(egui::CursorIcon::ResizeVertical)
                                                .on_hover_text(tr!(
                                                    "Потяните вниз, чтобы заполнить ячейки",
                                                    "Drag down to fill cells"
                                                ));
                                            ui.painter().rect_filled(handle_rect, 1.0, egui::Color32::from_rgb(55, 125, 190));
                                            if handle.dragged() || handle.drag_stopped() {
                                                if let Some(pointer) = ui.input(|input| {
                                                    input
                                                        .pointer
                                                        .interact_pos()
                                                        .or_else(|| input.pointer.latest_pos())
                                                }) {
                                                    let (top, left, bottom, right) = selection
                                                        .as_ref()
                                                        .and_then(|selection| {
                                                            Some((
                                                                selection.range_start?.0.min(selection.range_end?.0),
                                                                selection.range_start?.1.min(selection.range_end?.1),
                                                                selection.range_start?.0.max(selection.range_end?.0),
                                                                selection.range_start?.1.max(selection.range_end?.1),
                                                            ))
                                                        })
                                                        .unwrap_or((row, column, row, column));
                                                    let row_height = 22.0 * zoom;
                                                    let base_bottom = edit
                                                        .cell_rects
                                                        .iter()
                                                        .find(|(candidate_row, candidate_column, _)| {
                                                            *candidate_row == bottom
                                                                && *candidate_column == right
                                                        })
                                                        .map(|(_, _, rect)| rect.bottom())
                                                        .unwrap_or_else(|| response.rect.bottom());
                                                    let delta = ((pointer.y - base_bottom) / row_height).ceil() as isize;
                                                    let target = if delta >= 0 {
                                                        bottom.saturating_add(delta as usize)
                                                    } else {
                                                        top.saturating_sub((-delta) as usize)
                                                    };
                                                    if target < top || target > bottom {
                                                        edit.fill = Some((top, left, bottom, right, target));
                                                        edit.last_fill = edit.fill;
                                                    }
                                                }
                                                if handle.drag_stopped() {
                                                    edit.fill = edit.fill.or(edit.last_fill);
                                                    edit.fill_release = true;
                                                }
                                            }
                                        }
                                    }
                                    if response.secondary_clicked() {
                                        selected = Some((row, column));
                                        if let Some(edit) = edit.as_deref_mut() {
                                            edit.context_cell = Some((row, column));
                                        }
                                    }
                                    let _ = response.context_menu(|ui| {
                                        if let Some(edit) = edit.as_deref_mut() {
                                            let set = |edit: &mut InlineEdit, action: CellAction| {
                                                edit.context_action = Some(action);
                                            };
                                            if ui.button(tr!("Копировать строку", "Copy row")).clicked() {
                                                set(edit, CellAction::CopyRow);
                                                ui.close();
                                            }
                                            if ui.button(tr!("Копировать столбец", "Copy column")).clicked() {
                                                set(edit, CellAction::CopyColumn);
                                                ui.close();
                                            }
                                            if ui.button(tr!("Вставить", "Paste")).clicked() {
                                                set(edit, CellAction::Paste);
                                                ui.close();
                                            }
                                            if ui.button(tr!("Вставить строку выше", "Insert row above")).clicked() {
                                                set(edit, CellAction::InsertRow);
                                                ui.close();
                                            }
                                            if ui.button(tr!("Вставить столбец левее", "Insert column left")).clicked() {
                                                set(edit, CellAction::InsertColumn);
                                                ui.close();
                                            }
                                            if ui.button(tr!("Очистить", "Clear")).clicked() {
                                                set(edit, CellAction::Clear);
                                                ui.close();
                                            }
                                            ui.menu_button(tr!("Цвет", "Colour"), |ui| {
                                                for (label, color) in [
                                                    (tr!("Жёлтый", "Yellow"), [255, 235, 150]),
                                                    (tr!("Зелёный", "Green"), [190, 235, 190]),
                                                    (tr!("Голубой", "Blue"), [190, 225, 245]),
                                                    (tr!("Розовый", "Pink"), [248, 200, 210]),
                                                ] {
                                                    if ui.button(label).clicked() {
                                                        set(edit, CellAction::Color(color));
                                                        ui.close();
                                                    }
                                                }
                                                if ui.button(tr!("Без цвета", "No colour")).clicked() {
                                                    set(edit, CellAction::ClearColor);
                                                    ui.close();
                                                }
                                            });
                                        }
                                    });
                                    if ui.input(|input| input.modifiers.shift) {
                                        let range_click = ui.interact(
                                            response.rect,
                                            egui::Id::new(("workbook-range", row, column)),
                                            egui::Sense::click(),
                                        );
                                        if range_click.clicked() {
                                            selected = Some((row, column));
                                            if let Some(selection) = selection.as_deref_mut() {
                                                if selection.range_start.is_none() {
                                                    selection.range_start = Some((row, column));
                                                }
                                                selection.range_end = Some((row, column));
                                                selection.row = None;
                                                selection.column = None;
                                            }
                                        }
                                    }
                                    if response.clicked() {
                                        selected = Some((row, column));
                                        if let Some(selection) = selection.as_deref_mut() {
                                            if ui.input(|input| input.modifiers.shift)
                                                && selection.range_start.is_some()
                                            {
                                                selection.range_end = Some((row, column));
                                            } else {
                                                selection.range_start = Some((row, column));
                                                selection.range_end = Some((row, column));
                                            }
                                            selection.row = None;
                                            selection.column = None;
                                        }
                                    }
                                    if response.double_clicked() && !search.editable {
                                        if let Some(edit) = edit.as_deref_mut() {
                                            edit.dialog = Some((row, column));
                                        }
                                        selected = Some((row, column));
                                    }
                                    if is_target && search.scroll { response.scroll_to_me(Some(egui::Align::Center)); }
                                }
                                ui.end_row();
                            }
                        });
                });
            if let Some(edit) = edit.as_mut() {
                edit.horizontal_offset = scroll_output.state.offset.x;
                edit.vertical_offset = scroll_output.state.offset.y;
                edit.table_rect = Some(scroll_output.inner_rect);
            }
            draw_frozen_panes(
                ui,
                sheet,
                scroll_output.inner_rect,
                scroll_output.state.offset,
                &columns,
                &rows,
                &column_widths,
                zoom,
                search,
            );
            if sheet.row_count > MAX_PREVIEW_ROWS || sheet.column_count > MAX_PREVIEW_COLUMNS {
                ui.add_space(8.0 * zoom);
                ui.label(
                    egui::RichText::new(tfm!(
                        "Ограниченный просмотр: строки {}–{}, столбцы {}–{}. Поиск идёт по всем импортированным ячейкам всех листов.", "Bounded preview: rows {}–{}, columns {}–{}. Find searches all imported cells on all sheets.", rows.start + 1, rows.end, column_name(columns.start), column_name(columns.end - 1)
                    ))
                    .size(small_size)
                    .color(egui::Color32::DARK_GRAY),
                );
            }
        });
    selected
}

#[cfg(test)]
mod tests {
    use super::column_name;

    #[test]
    fn column_names_continue_after_z() {
        assert_eq!(column_name(0), "A");
        assert_eq!(column_name(25), "Z");
        assert_eq!(column_name(26), "AA");
    }

    #[test]
    fn far_find_target_is_visible_without_allocating_an_unbounded_grid() {
        for target in [0, 199, 200, 499, 9999] {
            let rows = super::preview_range(10000, 16, 200, Some(target));
            assert!(rows.contains(&target));
            assert!(rows.len() <= 200);
        }
        let columns = super::preview_range(30, 8, 26, Some(29));
        assert!(columns.contains(&29));
        assert_eq!(super::preview_range(0, 16, 200, None), 0..16);
    }
    #[test]
    fn decimal_display_is_view_only_and_non_numeric_values_are_unchanged() {
        assert_eq!(
            super::format_display_value("3.14159", Some(2), super::DecimalSeparator::Comma),
            "3,14"
        );
        assert_eq!(
            super::format_display_value("3.1000", Some(2), super::DecimalSeparator::Comma),
            "3,1"
        );
        assert_eq!(
            super::format_display_value("3,14159", Some(2), super::DecimalSeparator::Comma),
            "3,14"
        );
        assert_eq!(
            super::format_display_value("Кириллица", Some(2), super::DecimalSeparator::Comma),
            "Кириллица"
        );
        assert_eq!(
            super::format_display_value("=A1+B1", Some(2), super::DecimalSeparator::Comma),
            "=A1+B1"
        );
        assert_eq!(
            super::format_display_value("3.14159", None, super::DecimalSeparator::Comma),
            "3,14159"
        );
        assert_eq!(
            super::format_display_value("3.14159", Some(2), super::DecimalSeparator::Dot),
            "3.14"
        );
    }
    #[test]
    fn pasted_range_is_highlighted_and_uses_comma_display() {
        let path = std::env::temp_dir().join("notoffice-paste-highlight-test.xlsx");
        let sheet = crate::xlsx::SpreadsheetModel {
            sheet_name: "Data".into(),
            cells: Vec::new(),
            row_count: 0,
            column_count: 0,
        };
        let mut document = super::SpreadsheetDocument::from_sheets(vec![sheet]);
        document.editor = Some(crate::workbook_edit::WorkbookEditor::new(
            path,
            &document.sheets,
        ));
        document.selected_cell = Some((0, 0));
        let result = document.paste_grid("2.54\t3,5\n4\t5");
        assert_eq!(result.ok(), Some((2, 2)));
        assert_eq!(document.paste_highlight, Some((0, 0, 0, 1, 1)));
        assert_eq!(document.display_value(0, 0), "2,54");
        assert_eq!(document.display_value(0, 1), "3,5");
    }

    #[test]
    fn fill_colour_applies_to_range_row_and_column() {
        let sheet = crate::xlsx::SpreadsheetModel {
            sheet_name: "Data".into(),
            cells: (0..3)
                .flat_map(|row| {
                    (0..3).map(move |column| crate::xlsx::SpreadsheetCell {
                        row,
                        column,
                        value: format!("{row},{column}"),
                    })
                })
                .collect(),
            row_count: 3,
            column_count: 3,
        };
        let mut document = super::SpreadsheetDocument::from_sheets(vec![sheet]);
        let path = std::env::temp_dir().join("notoffice-fill-colour-test.xlsx");
        document.editor = Some(crate::workbook_edit::WorkbookEditor::new(
            path,
            &document.sheets,
        ));
        document.selection.range_start = Some((0, 0));
        document.selection.range_end = Some((1, 1));
        assert!(document.set_selection_fill(Some([255, 235, 150])));
        assert_eq!(document.formats.len(), 4);
        document.selection = super::TableSelection {
            row: Some(2),
            ..Default::default()
        };
        assert!(document.set_selection_fill(Some([190, 235, 190])));
        assert_eq!(document.formats.len(), 7);
        document.selection = super::TableSelection {
            column: Some(2),
            ..Default::default()
        };
        assert!(document.set_selection_fill(Some([190, 225, 245])));
        assert_eq!(document.formats.len(), 9);
        document.selection = super::TableSelection {
            range_start: Some((0, 0)),
            range_end: Some((2, 2)),
            ..Default::default()
        };
        assert!(document.set_selection_fill(None));
        assert!(document
            .formats
            .values()
            .all(|format| format.fill.is_none()));
    }

    #[test]
    fn filling_two_selected_numbers_continues_the_series() {
        let sheet = crate::xlsx::SpreadsheetModel {
            sheet_name: "Data".into(),
            cells: vec![
                crate::xlsx::SpreadsheetCell {
                    row: 0,
                    column: 0,
                    value: "1".into(),
                },
                crate::xlsx::SpreadsheetCell {
                    row: 1,
                    column: 0,
                    value: "2".into(),
                },
            ],
            row_count: 2,
            column_count: 1,
        };
        let mut document = super::SpreadsheetDocument::from_sheets(vec![sheet]);
        let path = std::env::temp_dir().join("notoffice-fill-test.xlsx");
        document.editor = Some(crate::workbook_edit::WorkbookEditor::new(
            path.clone(),
            &document.sheets,
        ));
        assert!(document.fill_range(0, 0, 1, 0, 4));
        let sheet = &document.sheets[0];
        assert_eq!(sheet.cell_value(2, 0), "3");
        assert_eq!(sheet.cell_value(3, 0), "4");
        assert_eq!(sheet.cell_value(4, 0), "5");
        let _ = std::fs::remove_file(path);
    }
}
