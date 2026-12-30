//! Structural edits of the DOCX model: splitting and joining paragraphs.
//!
//! The source XML is never rebuilt from the model. Each paragraph remembers
//! which source paragraphs it consists of, and Save cuts or joins the original
//! `w:p` elements accordingly, so drawings, bookmarks and unknown content stay.
use crate::docx::{
    Anchor, DocPosition, DocumentBlock, DocumentModel, Paragraph, ParagraphOrigin, TableRow,
    INSERTED,
};
use crate::docx_style::ListCounters;
use std::collections::HashSet;

impl DocumentModel {
    /// Lists of neighbouring paragraphs: the body between tables, every cell.
    fn containers(&self) -> impl Iterator<Item = Vec<usize>> + '_ {
        let mut lists = Vec::new();
        let mut body = Vec::new();
        for block in &self.blocks {
            match block {
                DocumentBlock::Paragraph(index) => body.push(*index),
                DocumentBlock::Table { rows, .. } => {
                    lists.push(std::mem::take(&mut body));
                    lists.extend(rows.iter().flat_map(|row| row.cells.iter().cloned()));
                }
            }
        }
        lists.push(body);
        lists.into_iter()
    }

    /// Paragraphs on the page from top to bottom, without hidden copies.
    pub fn reading_order(&self) -> Vec<usize> {
        self.containers().flatten().collect()
    }

    /// The paragraph next to this one in the same body or cell.
    pub fn neighbour(&self, paragraph: usize, forward: bool) -> Option<usize> {
        self.containers().find_map(|list| {
            let at = list.iter().position(|index| *index == paragraph)?;
            if forward {
                list.get(at + 1).copied()
            } else {
                list[..at].last().copied()
            }
        })
    }

    /// Paragraphs can be joined when their source elements are siblings with
    /// nothing but markers between them and neither one closes a section.
    fn can_join(&self, first: usize, second: usize) -> bool {
        let (a, b) = (&self.paragraphs[first], &self.paragraphs[second]);
        self.neighbour(first, true) == Some(second)
            && a.origin.group == b.origin.group
            && !a.origin.section_end
            && !b.origin.section_end
    }

    fn update_indexes(&mut self, update: impl Fn(&mut Vec<usize>)) {
        let mut blocks = Vec::with_capacity(self.blocks.len() + 1);
        for block in std::mem::take(&mut self.blocks) {
            match block {
                DocumentBlock::Paragraph(index) => {
                    let mut list = vec![index];
                    update(&mut list);
                    blocks.extend(list.into_iter().map(DocumentBlock::Paragraph));
                }
                DocumentBlock::Table {
                    mut rows,
                    grid_widths,
                } => {
                    let cells = |row: &mut TableRow| row.cells.iter_mut().for_each(&update);
                    rows.iter_mut().for_each(cells);
                    blocks.push(DocumentBlock::Table { rows, grid_widths });
                }
            }
        }
        self.blocks = blocks;
    }

    /// Append the second paragraph to the first one. Returns the caret at the
    /// joint, or `None` where Word would not join them either.
    pub fn join_paragraphs(&mut self, first: usize, second: usize) -> Option<DocPosition> {
        if !self.can_join(first, second) {
            return None;
        }
        let joint = DocPosition {
            paragraph: first,
            offset: self.paragraphs[first].len_chars(),
        };
        let tail = self.paragraphs.remove(second);
        self.update_indexes(|list| {
            list.retain(|index| *index != second);
            for index in list {
                *index -= usize::from(*index > second);
            }
        });
        let head = &mut self.paragraphs[first];
        // An empty line in front of text disappears together with its look.
        if joint.offset == 0 && tail.len_chars() > 0 {
            head.alignment = tail.alignment;
            head.layout = tail.layout;
            head.origin.props = tail.origin.props;
            head.origin.size = tail.origin.size;
            head.origin.format = tail.origin.format;
        }
        head.origin.heads.extend(tail.origin.heads);
        head.fragments.extend(tail.fragments);
        head.merge_fragments();
        self.structure_changed();
        Some(joint)
    }

    /// Start a new paragraph at the position. Returns the caret in it.
    pub fn split_paragraph(&mut self, at: DocPosition) -> DocPosition {
        let Some(head) = self.paragraphs.get_mut(at.paragraph) else {
            return at;
        };
        if head.origin.section_end {
            // The section break belongs to the end of this paragraph; a line
            // break keeps it in place.
            return self.replace_range(at, at, "\n");
        }
        let boundary = head.split_at(at.offset);
        let mut fragments = head.fragments.split_off(boundary);
        if fragments.is_empty() {
            // Typing on continues with the same character formatting.
            fragments.extend(head.fragments.last().cloned().map(|mut last| {
                last.text.clear();
                last
            }));
        }
        // Source paragraphs that start after the cut belong to the second half.
        let kept_until = head
            .fragments
            .iter()
            .rev()
            .find(|fragment| fragment.id != INSERTED)
            .and_then(|fragment| self.text_owners.get(fragment.id).copied())
            .or_else(|| {
                let first = head.origin.heads.first().copied();
                first.filter(|_| !head.origin.cut)
            });
        let kept = head
            .origin
            .heads
            .iter()
            .take_while(|index| kept_until.is_some_and(|until| **index <= until))
            .count();
        let heads = head.origin.heads.split_off(kept);
        let mut layout = head.layout.clone();
        layout.page_break_before = false;
        if layout.contextual {
            head.layout.after = 0;
            layout.before = 0;
        }
        self.next_key = self.next_key.max(self.paragraphs.len()) + 1;
        let head = &self.paragraphs[at.paragraph];
        let tail = Paragraph {
            fragments,
            page_break_after: false,
            alignment: head.alignment,
            layout,
            key: self.next_key,
            origin: ParagraphOrigin {
                heads,
                cut: true,
                ..head.origin.clone()
            },
        };
        let index = at.paragraph + 1;
        self.paragraphs.insert(index, tail);
        self.update_indexes(|list| {
            for index in list.iter_mut() {
                *index += usize::from(*index > at.paragraph);
            }
            if let Some(position) = list.iter().position(|index| *index == at.paragraph) {
                list.insert(position + 1, index);
            }
        });
        self.structure_changed();
        DocPosition {
            paragraph: index,
            offset: 0,
        }
    }

    /// Put text in place of the selection, starting a paragraph at every line
    /// end. Returns the caret after the text.
    pub fn insert_paragraphs(
        &mut self,
        start: DocPosition,
        end: DocPosition,
        text: &str,
    ) -> DocPosition {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        let mut lines = text.split('\n');
        let mut caret = self.replace_range(start, end, lines.next().unwrap_or_default());
        for line in lines {
            caret = self.split_paragraph(caret);
            caret = self.replace_range(caret, caret, line);
        }
        caret
    }

    /// Join everything a deletion emptied between two paragraphs.
    pub(crate) fn join_range(&mut self, first: usize, last: usize) {
        for index in (first + 1..=last.min(self.paragraphs.len().saturating_sub(1))).rev() {
            if let Some(previous) = self.neighbour(index, false).filter(|at| *at >= first) {
                self.join_paragraphs(previous, index);
            }
        }
    }

    /// The paragraph that now contains a source position.
    pub(crate) fn locate(&self, anchor: Anchor) -> Option<usize> {
        if let Some(id) = anchor.after {
            return self
                .paragraphs
                .iter()
                .rposition(|paragraph| paragraph.fragments.iter().any(|f| f.id == id));
        }
        let mut index = self
            .paragraphs
            .iter()
            .position(|paragraph| paragraph.origin.heads.contains(&anchor.paragraph))?;
        // Paragraphs made at the very start of the source one precede it.
        while self.paragraphs[index]
            .fragments
            .iter()
            .all(|fragment| fragment.id == INSERTED)
            && self
                .paragraphs
                .get(index + 1)
                .is_some_and(|next| next.origin.cut)
        {
            index += 1;
        }
        Some(index)
    }

    fn structure_changed(&mut self) {
        if !self.page_breaks.is_empty() {
            let breaks: HashSet<usize> = self
                .page_breaks
                .iter()
                .filter_map(|anchor| self.locate(*anchor))
                .collect();
            for (index, paragraph) in self.paragraphs.iter_mut().enumerate() {
                paragraph.page_break_after = breaks.contains(&index);
            }
        }
        self.number_lists();
    }

    /// Automatic list numbers, in page order.
    pub(crate) fn number_lists(&mut self) {
        if self.lists.is_empty() {
            return;
        }
        let mut counters = ListCounters::default();
        for index in self.reading_order() {
            let layout = &mut self.paragraphs[index].layout;
            layout.label = layout
                .list
                .and_then(|(id, level)| self.lists.label(id, level, &mut counters));
        }
    }
}
