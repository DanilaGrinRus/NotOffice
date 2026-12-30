use super::fonts::{document_face, family};
use super::layout::{
    estimated_table_row_height, fragment_point_size, paragraph_spacing, point_size,
    spaced_line_height, table_column_widths, twips_to_pixels, FlowBlock, ParagraphBox,
    PIXELS_PER_POINT,
};
use super::selection::{DocxSelection, Leave, ParagraphHit, Step};
use crate::tr;
use eframe::egui;
use egui::text::{CCursor, CCursorRange, LayoutJob, TextFormat};
use liteoffice::docx::{
    DocPosition, DocumentModel, Paragraph, ParagraphAlignment, ParagraphLayout, RunFormat, TableRow,
};
use liteoffice::search::{self, Hit as SearchHit, Target as SearchTarget};
use std::ops::Range;
use std::sync::Arc;

pub(crate) fn render_docx_image(
    ui: &mut egui::Ui,
    texture: Option<&egui::TextureHandle>,
    size_pt: [f32; 2],
    zoom: f32,
) -> egui::Response {
    let size = egui::vec2(size_pt[0], size_pt[1]) * PIXELS_PER_POINT * zoom;
    if let Some(texture) = texture {
        ui.image((texture.id(), size))
    } else {
        ui.add_sized(
            size,
            egui::Label::new(tr!(
                "Не удалось декодировать изображение для просмотра",
                "Image could not be decoded for preview"
            )),
        )
    }
}

pub(crate) struct ParagraphRenderOptions<'a> {
    pub(crate) content_width: f32,
    pub(crate) zoom: f32,
    /// Font names of the document model.
    pub(crate) fonts: &'a [String],
    pub(crate) query: &'a str,
    pub(crate) current_match: Option<SearchHit>,
    pub(crate) scroll_to_match: bool,
    pub(crate) selection: &'a mut Option<DocxSelection>,
    /// Paragraphs drawn in this frame, for selecting across editors.
    pub(crate) hits: &'a mut Vec<ParagraphHit>,
    pub(crate) leave: &'a mut Option<Leave>,
    pub(crate) editor_generation: u64,
    pub(crate) focus_pending: &'a mut bool,
    pub(crate) reveal_focused: bool,
}

pub(crate) fn docx_editor_id(generation: u64, paragraph_key: usize) -> egui::Id {
    egui::Id::new(("liteoffice-docx-text", generation, paragraph_key))
}

fn color(rgb: Option<[u8; 3]>) -> egui::Color32 {
    rgb.map_or(egui::Color32::BLACK, |[r, g, b]| {
        egui::Color32::from_rgb(r, g, b)
    })
}

fn text_format(
    ctx: &egui::Context,
    options: &ParagraphRenderOptions<'_>,
    layout: &ParagraphLayout,
    font: Option<u16>,
    points: f32,
    format: RunFormat,
    rgb: Option<[u8; 3]>,
) -> TextFormat {
    let (family, italics) = family(ctx, document_face(options.fonts, font), format);
    let font_id = egui::FontId::new(points * PIXELS_PER_POINT * options.zoom, family);
    let natural = ctx.fonts_mut(|fonts| fonts.row_height(&font_id));
    let color = color(rgb);
    let line = |enabled| {
        if enabled {
            egui::Stroke::new(options.zoom.max(1.0), color)
        } else {
            egui::Stroke::NONE
        }
    };
    TextFormat {
        font_id,
        color,
        italics,
        underline: line(format.underline),
        strikethrough: line(format.strike),
        line_height: Some(spaced_line_height(natural, layout, options.zoom)),
        ..Default::default()
    }
}

/// Move glyphs horizontally, together with everything already tessellated for
/// them: egui positions the caret from glyphs but paints from the mesh.
fn shift_row(placed: &mut egui::epaint::text::PlacedRow, shifts: &[f32]) {
    debug_assert_eq!(placed.glyphs.len(), shifts.len());
    let (Some(first), Some(last)) = (shifts.first().copied(), shifts.last().copied()) else {
        return;
    };
    // The row as a whole takes the first shift, its glyphs only the rest.
    placed.pos.x += first;
    if shifts.iter().all(|shift| *shift == first) {
        return;
    }
    let row = Arc::make_mut(&mut placed.row);
    let starts: Vec<f32> = row.glyphs.iter().map(|glyph| glyph.pos.x).collect();
    let glyph_vertices = row.visuals.glyph_vertex_range.clone();
    // Underlines and highlights are not tied to a glyph: follow the glyph they
    // start on.
    for (index, vertex) in row.visuals.mesh.vertices.iter_mut().enumerate() {
        if !glyph_vertices.contains(&index) {
            let glyph = starts.partition_point(|start| *start <= vertex.pos.x + 0.01);
            vertex.pos.x += shifts[glyph.saturating_sub(1)] - first;
        }
    }
    for (glyph, shift) in row.glyphs.iter_mut().zip(shifts) {
        glyph.pos.x += shift - first;
        if !glyph.uv_rect.is_nothing() {
            let start = glyph.first_vertex as usize;
            for vertex in &mut row.visuals.mesh.vertices[start..start + 4] {
                vertex.pos.x += shift - first;
            }
        }
    }
    row.size.x += last - first;
    row.visuals.mesh_bounds = row.visuals.mesh.calc_bounds();
}

/// egui underlines at the bottom of the line, which is far away from the text
/// when the document has larger line spacing. Word stays below the baseline.
fn raise_underlines(galley: Arc<egui::Galley>, pixels_per_point: f32) -> Arc<egui::Galley> {
    let mut sections = galley.job.sections.iter();
    if !sections.any(|section| section.format.underline != egui::Stroke::NONE) {
        return galley;
    }
    let mut galley = Arc::unwrap_or_clone(galley);
    for placed in &mut galley.rows {
        let row = Arc::make_mut(&mut placed.row);
        let glyphs = &row.glyphs;
        let after_glyphs = row.visuals.glyph_vertex_range.end;
        for vertex in &mut row.visuals.mesh.vertices[after_glyphs..] {
            let index = glyphs.partition_point(|glyph| glyph.pos.x <= vertex.pos.x - 0.01);
            let Some(glyph) = glyphs.get(index.saturating_sub(1)) else {
                continue;
            };
            // A line through the text is above the baseline and stays there.
            let distance = glyph.logical_rect().bottom() - glyph.pos.y;
            let raise = distance - 0.12 * glyph.font_height;
            if raise > 0.0 && vertex.pos.y > glyph.pos.y + 0.5 * distance {
                vertex.pos.y -= (raise * pixels_per_point).round() / pixels_per_point;
            }
        }
    }
    Arc::new(galley)
}

/// Apply alignment, hanging indents and tab stops, which egui cannot combine
/// with an indented first line.
fn align_rows(
    galley: Arc<egui::Galley>,
    geometry: &ParagraphBox,
    alignment: ParagraphAlignment,
    first_line: f32,
    tabs: &[f32],
    pixels_per_point: f32,
) -> Arc<egui::Galley> {
    let has_tabs = galley.job.text.contains('\t');
    if alignment == ParagraphAlignment::Left && geometry.hanging == 0.0 && !has_tabs {
        return galley;
    }
    let round = |x: f32| (x * pixels_per_point).round() / pixels_per_point;
    let mut galley = Arc::unwrap_or_clone(galley);
    let row_count = galley.rows.len();
    for (index, row) in galley.rows.iter_mut().enumerate() {
        let hanging = if index == 0 { 0.0 } else { geometry.hanging };
        let is_last = index + 1 == row_count || row.ends_with_newline;
        // Spaces at the wrap point do not take part in alignment.
        let visible = row.glyphs.len()
            - row
                .glyphs
                .iter()
                .rev()
                .take_while(|glyph| glyph.chr == ' ')
                .count();
        let Some(last_glyph) = visible.checked_sub(1).map(|last| row.glyphs[last]) else {
            let empty = geometry.wrap_width() - if index == 0 { first_line } else { 0.0 };
            let shift = match alignment {
                ParagraphAlignment::Center => empty / 2.0,
                ParagraphAlignment::Right => empty,
                _ => 0.0,
            } + hanging;
            if row.glyphs.is_empty() {
                row.pos.x += round(shift);
            } else {
                let shifts = vec![round(shift); row.glyphs.len()];
                shift_row(row, &shifts);
            }
            continue;
        };
        let row_end = last_glyph.pos.x + last_glyph.size().x;
        let free = (geometry.wrap_width() - row_end).max(0.0);
        let mut shifts = Vec::with_capacity(row.glyphs.len());
        let mut shift = hanging;
        let mut space_width = 0.0;
        match alignment {
            ParagraphAlignment::Center => shift += free / 2.0,
            ParagraphAlignment::Right => shift += free,
            ParagraphAlignment::Justify if !is_last => {
                let spaces = row.glyphs[..visible]
                    .iter()
                    .skip_while(|glyph| glyph.chr == ' ')
                    .filter(|glyph| glyph.chr == ' ')
                    .count();
                if spaces > 0 {
                    space_width = free / spaces as f32;
                }
            }
            _ => {}
        }
        let mut tab_space = free;
        let mut leading = true;
        for (glyph_index, glyph) in row.glyphs.iter().enumerate() {
            shifts.push(round(shift));
            leading &= glyph.chr == ' ';
            if glyph.chr == ' ' && !leading && glyph_index < visible {
                shift += space_width;
            } else if glyph.chr == '\t'
                && matches!(
                    alignment,
                    ParagraphAlignment::Left | ParagraphAlignment::Justify
                )
                && space_width == 0.0
            {
                let start = geometry.left + glyph.pos.x + shift;
                let stop = tabs
                    .iter()
                    .copied()
                    .find(|stop| *stop > start + 1.0)
                    .unwrap_or_else(|| {
                        // The last entry is the default distance.
                        let step = tabs.last().copied().unwrap_or(48.0).max(1.0);
                        ((start + 1.0) / step).ceil() * step
                    });
                let extra = stop - start - glyph.size().x;
                // A stop that would push text off the page is ignored.
                if extra <= tab_space {
                    shift += extra;
                    tab_space -= extra;
                }
            }
        }
        shift_row(row, &shifts);
    }
    galley.rect = galley
        .rows
        .iter()
        .fold(egui::Rect::NOTHING, |rect, row| rect.union(row.rect()));
    galley.rect.min.x = 0.0;
    galley.rect.max.x = galley.rect.max.x.max(geometry.width);
    galley.mesh_bounds = galley.rows.iter().fold(egui::Rect::NOTHING, |rect, row| {
        rect.union(row.visuals.mesh_bounds.translate(row.pos.to_vec2()))
    });
    Arc::new(galley)
}

/// Whether this block contains the editor with the given widget id.
pub(crate) fn block_has_editor(
    block: &FlowBlock,
    model: &DocumentModel,
    generation: u64,
    id: egui::Id,
) -> bool {
    let matches = |index: &usize| docx_editor_id(generation, model.paragraphs[*index].key) == id;
    match block {
        FlowBlock::Paragraph(index) => matches(index),
        FlowBlock::TableRow { row, .. } => row.cells.iter().flatten().any(matches),
        FlowBlock::Image { .. } => false,
    }
}

pub(crate) fn render_paragraph(
    ui: &mut egui::Ui,
    paragraph: &mut Paragraph,
    paragraph_index: usize,
    options: &mut ParagraphRenderOptions<'_>,
) {
    ui.scope(|ui| {
        ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
        ui.spacing_mut().interact_size.y = 0.0;
        render_paragraph_contents(ui, paragraph, paragraph_index, options);
    });
}

fn render_paragraph_contents(
    ui: &mut egui::Ui,
    paragraph: &mut Paragraph,
    paragraph_index: usize,
    options: &mut ParagraphRenderOptions<'_>,
) {
    let geometry = ParagraphBox::new(&paragraph.layout, options.content_width, options.zoom);
    let mark = paragraph.layout.mark;
    let mark_format = text_format(
        ui.ctx(),
        options,
        &paragraph.layout,
        mark.font,
        point_size(
            paragraph
                .fragments
                .first()
                .map_or(mark.size, |fragment| fragment.size_half_points()),
        ),
        mark.format,
        mark.color,
    );
    let label = paragraph.layout.label.as_ref().map(|label| {
        let mut job = LayoutJob::default();
        job.append(label, 0.0, mark_format.clone());
        ui.fonts_mut(|fonts| fonts.layout_job(job))
    });
    // The label sits in the hanging space; a longer one pushes the text away.
    let label_offset =
        twips_to_pixels(paragraph.layout.first_line as f32, options.zoom).max(-geometry.left);
    let first_line = match &label {
        Some(label) => {
            let gap = 4.0 * options.zoom;
            (label_offset + label.size().x + gap).max(0.0)
        }
        None => geometry.first_line,
    };
    let origin = ui.cursor().min;
    if let Some(label) = label {
        let position = origin + egui::vec2(geometry.left + label_offset, 0.0);
        ui.painter().galley(position, label, egui::Color32::BLACK);
    }
    let original = paragraph.text();
    let matches = search::ranges(&original, options.query, search::MAX_HITS);
    let active = options
        .current_match
        .as_ref()
        .filter(|hit| hit.target == SearchTarget::DocxParagraph(paragraph_index))
        .map(|hit| hit.bytes.clone());
    let id = docx_editor_id(options.editor_generation, paragraph.key);
    let focus_now = *options.focus_pending && ui.is_enabled() && ui.input(|input| input.focused);
    if focus_now {
        // Focus before processing Text events, not after drawing.
        ui.memory_mut(|memory| memory.request_focus(id));
        *options.focus_pending = false;
    }

    let tabs: Vec<f32> = paragraph
        .layout
        .tabs
        .iter()
        .map(|stop| twips_to_pixels(*stop as f32, options.zoom))
        .chain([twips_to_pixels(720.0, options.zoom)])
        .collect();
    let selected = options
        .selection
        .map(|selection| selection.within(paragraph_index, original.chars().count()))
        .filter(|range| !range.is_empty())
        .map(|range| {
            let byte = |index: usize| {
                original
                    .char_indices()
                    .nth(index)
                    .map_or(original.len(), |(byte, _)| byte)
            };
            byte(range.start)..byte(range.end)
        });
    let before = egui::text_edit::TextEditState::load(ui.ctx(), id)
        .and_then(|state| state.cursor.char_range());
    let had_focus = ui.memory(|memory| memory.has_focus(id));
    let render: &ParagraphRenderOptions<'_> = options;
    let source: &Paragraph = paragraph;
    let mut layouter = |ui: &egui::Ui, text: &dyn egui::TextBuffer, _wrap_width: f32| {
        let text = text.as_str();
        // While typing, egui lays out the new text before the model has it.
        let edited = (text != original).then(|| {
            let mut edited = source.clone();
            edited.set_text(text);
            edited
        });
        let shown = edited.as_ref().filter(|edited| edited.text() == text);
        let mut job = LayoutJob::default();
        job.wrap.max_width = geometry.wrap_width();
        let mut offset = 0;
        let mut append = |part: &str, format: TextFormat| {
            let indent = if job.sections.is_empty() {
                first_line
            } else {
                0.0
            };
            job.append(part, indent, format);
        };
        let format_of = |fragment: &liteoffice::docx::TextFragment| {
            text_format(
                ui.ctx(),
                render,
                &source.layout,
                fragment.style.font,
                fragment_point_size(fragment),
                fragment.visible_format(),
                fragment.style.color,
            )
        };
        if edited.is_some() && shown.is_none() {
            // Pasted control characters are dropped by the model; keep this
            // single frame consistent with the editor's own buffer.
            let format = source.fragments.first().map(format_of);
            append(text, format.unwrap_or_else(|| mark_format.clone()));
        } else if text.is_empty() && source.fragments.is_empty() {
            append(text, mark_format.clone());
        } else {
            for fragment in &shown.unwrap_or(source).fragments {
                let format = format_of(fragment);
                let range = offset..offset + fragment.text.len();
                offset = range.end;
                if edited.is_some() || (matches.is_empty() && selected.is_none()) {
                    append(&fragment.text, format);
                    continue;
                }
                for (part, background) in
                    highlighted_parts(&range, &matches, active.as_ref(), selected.as_ref())
                {
                    let mut format = format.clone();
                    format.background = background;
                    append(&text[part], format);
                }
            }
        }
        let galley = ui.fonts_mut(|fonts| fonts.layout_job(job));
        let pixels_per_point = ui.ctx().pixels_per_point();
        align_rows(
            raise_underlines(galley, pixels_per_point),
            &geometry,
            source.alignment,
            first_line,
            &tabs,
            pixels_per_point,
        )
    };

    let mut text = original.clone();
    let output = ui
        .horizontal_top(|ui| {
            ui.add_space(geometry.left);
            ui.scope(|ui| {
                // The document paints one selection for all paragraphs; it
                // stays visible while a toolbar control has the focus.
                ui.visuals_mut().selection.bg_fill = egui::Color32::TRANSPARENT;
                egui::TextEdit::multiline(&mut text)
                    .id(id)
                    .cursor_at_end(false)
                    .desired_rows(1)
                    .desired_width(geometry.width)
                    .margin(egui::Margin::ZERO)
                    .font(egui::FontId::proportional(1.0))
                    .text_color(egui::Color32::BLACK)
                    .layouter(&mut layouter)
                    .frame(false)
                    .show(ui)
            })
            .inner
        })
        .inner;
    let response = &output.response;
    if response.double_clicked() {
        if let Some(pointer) = response.interact_pointer_pos() {
            let cursor = output.galley.cursor_from_pos(pointer - output.galley_pos);
            let (start, end) =
                liteoffice::text_document::TextDocument::unicode_word_range(&text, cursor.index);
            let mut state = output.state.clone();
            state.cursor.set_char_range(Some(CCursorRange::two(
                CCursor::new(start),
                CCursor::new(end),
            )));
            state.store(ui.ctx(), id);
        }
    }
    if text != original {
        paragraph.set_text(&text);
    }
    options.hits.push(ParagraphHit {
        paragraph: paragraph_index,
        rect: response.rect,
        galley: output.galley.clone(),
        galley_pos: output.galley_pos,
    });
    if let Some(range) = output.cursor_range.filter(|_| response.has_focus()) {
        let at = |offset| DocPosition {
            paragraph: paragraph_index,
            offset,
        };
        let now = range;
        let pressed = response.is_pointer_button_down_on()
            && ui.input(|input| input.pointer.primary_pressed());
        // Only the user's own caret movement replaces the selection: otherwise
        // a frame after Ctrl+A would shrink it to the focused paragraph.
        if before != Some(now) || pressed || options.selection.is_none() {
            let extended = options
                .selection
                .filter(|_| pressed && ui.input(|input| input.modifiers.shift))
                .filter(|selection| selection.anchor.paragraph != paragraph_index);
            *options.selection = Some(match extended {
                Some(selection) => DocxSelection {
                    anchor: selection.anchor,
                    head: at(now.primary.index),
                    spans: true,
                },
                None => DocxSelection {
                    anchor: at(now.secondary.index),
                    head: at(now.primary.index),
                    spans: false,
                },
            });
            ui.ctx().request_repaint();
        }
        if let Some(before) = before.filter(|_| had_focus && text == original) {
            let caret = output.galley.layout_from_cursor(before.primary);
            let last_row = output.galley.rows.len().saturating_sub(1);
            let length = original.chars().count();
            let step = ui.input(|input| {
                let pressed = |key| input.key_pressed(key);
                let plain = !input.modifiers.command && !input.modifiers.alt;
                if !plain {
                    None
                } else if pressed(egui::Key::ArrowDown) && caret.row == last_row {
                    Some(Step::Down)
                } else if pressed(egui::Key::ArrowUp) && caret.row == 0 {
                    Some(Step::Up)
                } else if pressed(egui::Key::ArrowRight) && before.primary.index >= length {
                    Some(Step::Right)
                } else if pressed(egui::Key::ArrowLeft) && before.primary.index == 0 {
                    Some(Step::Left)
                } else {
                    None
                }
            });
            if let Some(step) = step {
                let x = output.galley.pos_from_cursor(before.primary).center().x;
                *options.leave = Some(Leave {
                    paragraph: paragraph_index,
                    step,
                    x: output.galley_pos.x + x,
                    extend: ui.input(|input| input.modifiers.shift),
                });
            }
        }
    }
    if let Some(hit) = active.filter(|_| options.scroll_to_match) {
        let start = original.get(..hit.start).unwrap_or_default();
        let cursor = CCursor::new(start.chars().count());
        let rect = output.galley.pos_from_cursor(cursor);
        ui.scroll_to_rect(
            rect.translate(output.galley_pos.to_vec2()),
            Some(egui::Align::Center),
        );
    }
    if focus_now || (options.reveal_focused && response.has_focus()) {
        // Minimal scrolling, only when needed: at high zoom the top margin may
        // otherwise place the first caret below a short viewport. Reveal the
        // caret, not the paragraph: that is wider than a zoomed-in window.
        let cursor = output
            .cursor_range
            .map_or_else(Default::default, |range| range.primary);
        let caret = output.galley.pos_from_cursor(cursor);
        ui.scroll_to_rect(caret.translate(output.galley_pos.to_vec2()), None);
    }
}

/// Split one fragment at the edges of search hits and of the selection.
fn highlighted_parts(
    fragment: &Range<usize>,
    matches: &[Range<usize>],
    active: Option<&Range<usize>>,
    selected: Option<&Range<usize>>,
) -> Vec<(Range<usize>, egui::Color32)> {
    let mut edges: Vec<usize> = matches
        .iter()
        .chain(selected)
        .flat_map(|range| [range.start, range.end])
        .filter(|edge| fragment.start < *edge && *edge < fragment.end)
        .chain([fragment.start, fragment.end])
        .collect();
    edges.sort_unstable();
    edges.dedup();
    if edges.len() < 2 {
        return vec![(fragment.clone(), egui::Color32::TRANSPARENT)];
    }
    edges
        .windows(2)
        .map(|edge| {
            let inside = |range: &Range<usize>| range.start <= edge[0] && edge[1] <= range.end;
            let color = if selected.is_some_and(inside) {
                crate::ui_theme::selection()
            } else if active.is_some_and(inside) {
                egui::Color32::from_rgb(255, 214, 120)
            } else if matches.iter().any(inside) {
                egui::Color32::from_rgb(255, 244, 185)
            } else {
                egui::Color32::TRANSPARENT
            };
            (edge[0]..edge[1], color)
        })
        .collect()
}

pub(crate) fn render_table_row(
    ui: &mut egui::Ui,
    model: &mut DocumentModel,
    row: &TableRow,
    grid_widths: &[u32],
    column_count: usize,
    options: &mut ParagraphRenderOptions<'_>,
) {
    let column_widths = table_column_widths(
        options.content_width,
        grid_widths,
        column_count,
        ui.spacing().item_spacing.x,
    );
    let row_height = estimated_table_row_height(row, model, &column_widths, options.zoom);
    let page_content_width = options.content_width;
    ui.horizontal_top(|ui| {
        for (cell_index, cell_width) in column_widths.iter().enumerate() {
            let cell = row.cells.get(cell_index).map(Vec::as_slice).unwrap_or(&[]);
            ui.allocate_ui_with_layout(
                egui::vec2(*cell_width, row_height),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    egui::Frame::NONE
                        .fill(egui::Color32::from_gray(250))
                        .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_gray(190)))
                        .inner_margin(4.0 * options.zoom)
                        .show(ui, |ui| {
                            ui.set_min_width(*cell_width - 8.0 * options.zoom);
                            ui.set_min_height(row_height - 8.0 * options.zoom);
                            options.content_width = *cell_width - 8.0 * options.zoom;
                            let mut previous_after = None;
                            for paragraph_index in cell {
                                let paragraph = &model.paragraphs[*paragraph_index];
                                let (before, after) = paragraph_spacing(paragraph, options.zoom);
                                if let Some(previous) = previous_after.replace(after) {
                                    ui.add_space(before.max(previous));
                                }
                                render_paragraph(
                                    ui,
                                    &mut model.paragraphs[*paragraph_index],
                                    *paragraph_index,
                                    options,
                                );
                            }
                        });
                },
            );
        }
    });
    options.content_width = page_content_width;
}
#[cfg(test)]
mod word_tests {
    use liteoffice::text_document::TextDocument;

    #[test]
    fn selects_cyrillic_and_latin_words_without_sentence_punctuation() {
        let text = "Привет, мир! Hello_world";
        assert_eq!(TextDocument::unicode_word_range(text, 2), (0, 6));
        assert_eq!(TextDocument::unicode_word_range(text, 8), (8, 11));
        assert_eq!(TextDocument::unicode_word_range(text, 13), (13, 24));
        assert_eq!(TextDocument::unicode_word_range(text, 21), (13, 24));
    }
}
