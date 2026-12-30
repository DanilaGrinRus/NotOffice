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

impl ParagraphOrigin {
    /// Neighbours can be joined when their source elements are siblings with
    /// nothing but markers between them and neither one closes a section.
    fn can_join(&self, next: &Self) -> bool {
        self.group == next.group && !self.section_end && !next.section_end
    }
}

impl Paragraph {
    /// Take over the content of the following paragraph.
    fn append(&mut self, next: Self) {
        // An empty line in front of text disappears together with its look.
        let has_text = |paragraph: &Self| paragraph.fragments.iter().any(|f| !f.text.is_empty());
        if !has_text(self) && has_text(&next) {
            self.alignment = next.alignment;
            self.layout = next.layout;
            self.origin.props = next.origin.props;
            self.origin.size = next.origin.size;
            self.origin.format = next.origin.format;
        }
        self.origin.solid |= next.origin.solid;
        self.origin.heads.extend(next.origin.heads);
        self.fragments.extend(next.fragments);
    }

    /// Cut the paragraph in two and return the second half.
    fn split_off(&mut self, offset: usize, key: usize, owners: &[usize]) -> Self {
        let boundary = if offset >= self.len_chars() {
            self.fragments.len()
        } else {
            self.split_at(offset)
        };
        let mut fragments = self.fragments.split_off(boundary);
        if fragments.is_empty() {
            // Typing on continues with the same character formatting, as new
            // text behind everything that belongs to this paragraph.
            fragments.extend(self.fragments.last().cloned().map(|mut last| {
                last.text.clear();
                if last.id != INSERTED {
                    last.look = Some(last.id);
                    last.id = INSERTED;
                }
                last
            }));
        }
        // Source paragraphs that start after the cut belong to the second half.
        let kept_until = self
            .fragments
            .iter()
            .rev()
            .find(|fragment| fragment.id != INSERTED)
            .and_then(|fragment| owners.get(fragment.id).copied())
            .or_else(|| {
                let first = self.origin.heads.first().copied();
                first.filter(|_| !self.origin.cut)
            });
        let kept = self
            .origin
            .heads
            .iter()
            .take_while(|index| kept_until.is_some_and(|until| **index <= until))
            .count();
        let heads = self.origin.heads.split_off(kept);
        let mut layout = self.layout.clone();
        layout.page_break_before = false;
        if layout.contextual {
            self.layout.after = 0;
            layout.before = 0;
        }
        Self {
            fragments,
            page_break_after: false,
            alignment: self.alignment,
            layout,
            key,
            origin: ParagraphOrigin {
                heads,
                cut: true,
                ..self.origin.clone()
            },
        }
    }
}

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

    fn can_join(&self, first: usize, second: usize) -> bool {
        let (a, b) = (&self.paragraphs[first], &self.paragraphs[second]);
        self.neighbour(first, true) == Some(second) && a.origin.can_join(&b.origin)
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
        self.join_all(&[vec![first, second]]);
        Some(joint)
    }

    /// Join everything a deletion emptied between two paragraphs.
    pub(crate) fn join_range(&mut self, first: usize, last: usize) {
        let mut groups: Vec<Vec<usize>> = Vec::new();
        for list in self.containers() {
            let mut group: Vec<usize> = Vec::new();
            for index in list {
                if !(first..=last).contains(&index) {
                    continue;
                }
                let joins = group.last().is_some_and(|previous| {
                    self.paragraphs[*previous]
                        .origin
                        .can_join(&self.paragraphs[index].origin)
                });
                if !joins {
                    groups.push(std::mem::take(&mut group));
                }
                group.push(index);
            }
            groups.push(group);
        }
        groups.retain(|group| group.len() > 1);
        self.join_all(&groups);
    }

    /// Merge each group of neighbours into its first paragraph, renumbering
    /// the document once however many there are.
    fn join_all(&mut self, groups: &[Vec<usize>]) {
        if groups.is_empty() {
            return;
        }
        let mut target: Vec<usize> = (0..self.paragraphs.len()).collect();
        for group in groups {
            for index in &group[1..] {
                target[*index] = group[0];
            }
        }
        let mut position = vec![usize::MAX; target.len()];
        let mut kept: Vec<Paragraph> = Vec::with_capacity(target.len());
        for (index, paragraph) in std::mem::take(&mut self.paragraphs).into_iter().enumerate() {
            if target[index] == index {
                position[index] = kept.len();
                kept.push(paragraph);
            } else {
                kept[position[target[index]]].append(paragraph);
            }
        }
        for group in groups {
            kept[position[group[0]]].merge_fragments();
        }
        self.paragraphs = kept;
        self.update_indexes(|list| {
            list.retain(|index| position[*index] != usize::MAX);
            for index in list {
                *index = position[*index];
            }
        });
        self.structure_changed();
    }

    /// Start a new paragraph at the position. Returns the caret in it.
    pub fn split_paragraph(&mut self, at: DocPosition) -> DocPosition {
        self.insert_paragraphs(at, at, "\n")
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
        let single = !text.contains('\n');
        let indivisible = self
            .paragraphs
            .get(start.paragraph)
            .is_none_or(|paragraph| paragraph.origin.section_end || paragraph.origin.solid);
        if single || indivisible {
            // The section break belongs to the end of its paragraph; line
            // breaks keep it in place.
            return self.replace_range(start, end, &text);
        }
        let mut lines = text.split('\n');
        let caret = self.replace_range(start, end, lines.next().unwrap_or_default());
        self.next_key = self.next_key.max(self.paragraphs.len());
        let mut added: Vec<Paragraph> = Vec::new();
        let mut cut = caret.offset;
        let mut offset = 0;
        for line in lines {
            self.next_key += 1;
            let key = self.next_key;
            let owners = self.text_owners.clone();
            let head = added
                .last_mut()
                .unwrap_or(&mut self.paragraphs[caret.paragraph]);
            let mut tail = head.split_off(cut, key, &owners);
            let length = tail.len_chars();
            let rest = tail.text();
            tail.set_text(&format!("{line}{rest}"));
            // Characters that XML forbids were left out.
            offset = tail.len_chars() - length;
            cut = offset;
            added.push(tail);
        }
        let first = caret.paragraph;
        let count = added.len();
        self.paragraphs.splice(first + 1..first + 1, added);
        self.update_indexes(|list| {
            for index in list.iter_mut() {
                *index += if *index > first { count } else { 0 };
            }
            if let Some(position) = list.iter().position(|index| *index == first) {
                list.splice(position + 1..position + 1, first + 1..=first + count);
            }
        });
        self.structure_changed();
        DocPosition {
            paragraph: first + count,
            offset,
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
        self.paragraphs
            .iter()
            .position(|paragraph| paragraph.origin.heads.contains(&anchor.paragraph))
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
