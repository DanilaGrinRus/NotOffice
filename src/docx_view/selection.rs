//! Selection of the whole DOCX, independent of which editor has the focus.
//!
//! Every paragraph is its own egui editor. This state joins them: it survives
//! a click on the toolbar and can span paragraphs and table cells.
use super::render::docx_editor_id;
use eframe::egui;
use egui::text::{CCursor, CCursorRange};
use liteoffice::docx::{DocPosition, DocumentModel};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct DocxSelection {
    pub(crate) anchor: DocPosition,
    pub(crate) head: DocPosition,
    /// Made by the document (Ctrl+A, dragging across paragraphs), so keys must
    /// act on it here; otherwise the focused editor already handles them.
    pub(crate) spans: bool,
}

impl DocxSelection {
    pub(crate) fn caret(position: DocPosition) -> Self {
        Self {
            anchor: position,
            head: position,
            spans: false,
        }
    }

    pub(crate) fn all(model: &DocumentModel) -> Self {
        Self {
            anchor: DocPosition::default(),
            head: model.end(),
            spans: true,
        }
    }

    /// Keep the positions valid after the document changed under them.
    pub(crate) fn clamped(self, model: &DocumentModel) -> Self {
        let clamp = |position: DocPosition| {
            let paragraph = position
                .paragraph
                .min(model.paragraphs.len().saturating_sub(1));
            let length = model.paragraphs.get(paragraph).map_or(0, |p| p.len_chars());
            DocPosition {
                paragraph,
                offset: position.offset.min(length),
            }
        };
        Self {
            anchor: clamp(self.anchor),
            head: clamp(self.head),
            ..self
        }
    }

    pub(crate) fn range(&self) -> (DocPosition, DocPosition) {
        (self.anchor.min(self.head), self.anchor.max(self.head))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.anchor == self.head
    }

    /// Selected characters of one paragraph.
    pub(crate) fn within(&self, paragraph: usize, length: usize) -> std::ops::Range<usize> {
        let (start, end) = self.range();
        if paragraph < start.paragraph || paragraph > end.paragraph {
            return 0..0;
        }
        let from = if paragraph == start.paragraph {
            start.offset.min(length)
        } else {
            0
        };
        let to = if paragraph == end.paragraph {
            end.offset.min(length)
        } else {
            length
        };
        from..to.max(from)
    }

    /// What formatting applies to: the selection, or the word at the caret.
    pub(crate) fn target(&self, model: &DocumentModel) -> Option<(DocPosition, DocPosition)> {
        if !self.is_empty() {
            return Some(self.range());
        }
        let text = model.paragraphs.get(self.head.paragraph)?.text();
        let (start, end) = liteoffice::text_document::TextDocument::unicode_word_range(
            &text,
            self.head.offset.min(text.chars().count()),
        );
        let at = |offset| DocPosition {
            paragraph: self.head.paragraph,
            offset,
        };
        (start < end).then(|| (at(start), at(end)))
    }
}

/// A paragraph laid out in this frame, for hit tests across editors.
pub(crate) struct ParagraphHit {
    pub(crate) paragraph: usize,
    pub(crate) rect: egui::Rect,
    pub(crate) galley: Arc<egui::Galley>,
    pub(crate) galley_pos: egui::Pos2,
}

impl ParagraphHit {
    pub(crate) fn position(&self, pointer: egui::Pos2) -> DocPosition {
        let cursor = self.galley.cursor_from_pos(pointer - self.galley_pos);
        DocPosition {
            paragraph: self.paragraph,
            offset: cursor.ccursor.index,
        }
    }
}

/// The paragraph under the pointer, or the nearest one.
pub(crate) fn hit_test(hits: &[ParagraphHit], pointer: egui::Pos2) -> Option<DocPosition> {
    hits.iter()
        .min_by(|a, b| {
            let distance = |hit: &ParagraphHit| hit.rect.distance_sq_to_pos(pointer);
            distance(a).total_cmp(&distance(b))
        })
        .map(|hit| hit.position(pointer))
}

/// Move the keyboard focus and caret into a paragraph.
pub(crate) fn place_caret(
    ctx: &egui::Context,
    model: &DocumentModel,
    generation: u64,
    anchor: usize,
    head: DocPosition,
) {
    let Some(paragraph) = model.paragraphs.get(head.paragraph) else {
        return;
    };
    let id = docx_editor_id(generation, paragraph.key);
    let mut state = egui::text_edit::TextEditState::load(ctx, id).unwrap_or_default();
    state.cursor.set_char_range(Some(CCursorRange::two(
        CCursor::new(anchor),
        CCursor::new(head.offset),
    )));
    state.store(ctx, id);
    ctx.memory_mut(|memory| memory.request_focus(id));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    Up,
    Down,
    Left,
    Right,
}

/// The caret left its paragraph with an arrow key.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Leave {
    pub(crate) paragraph: usize,
    pub(crate) step: Step,
    pub(crate) x: f32,
    pub(crate) extend: bool,
}

/// Where the caret lands in the neighbouring paragraph.
pub(crate) fn enter_neighbour(
    model: &DocumentModel,
    hits: &[ParagraphHit],
    leave: Leave,
) -> Option<DocPosition> {
    let forward = matches!(leave.step, Step::Down | Step::Right);
    let order = model.reading_order();
    let at = order.iter().position(|index| *index == leave.paragraph)?;
    let paragraph = *if forward {
        order.get(at + 1)?
    } else {
        order[..at].last()?
    };
    let length = model.paragraphs[paragraph].len_chars();
    let hit = hits.iter().find(|hit| hit.paragraph == paragraph);
    let offset = match (leave.step, hit) {
        (Step::Right, _) => 0,
        (Step::Left, _) => length,
        (Step::Down, Some(hit)) => {
            let y = hit.galley_pos.y + 1.0;
            hit.position(egui::pos2(leave.x, y)).offset
        }
        (Step::Up, Some(hit)) => {
            let y = hit.galley_pos.y + hit.galley.rect.bottom() - 1.0;
            hit.position(egui::pos2(leave.x, y)).offset
        }
        (Step::Down, None) => 0,
        (Step::Up, None) => length,
    };
    Some(DocPosition { paragraph, offset })
}
