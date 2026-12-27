use super::fonts::{advance_em, document_face, Face};
use crate::{print, FRAGMENT_HEIGHT, FRAGMENT_MIN_WIDTH};
use liteoffice::docx::{
    DocumentBlock, DocumentModel, DocxImage, LineRule, Paragraph, ParagraphLayout, TableRow,
    TextFragment,
};
use std::ops::Range;

/// Screen pixels per typographic point at 100% zoom, as in every other view.
pub(crate) const PIXELS_PER_POINT: f32 = 96.0 / 72.0;
const DEFAULT_POINT_SIZE: f32 = 12.0;

pub(crate) fn twips_to_pixels(twips: f32, zoom: f32) -> f32 {
    twips / 20.0 * PIXELS_PER_POINT * zoom
}

pub(crate) fn point_size(half_points: Option<u16>) -> f32 {
    half_points.map_or(DEFAULT_POINT_SIZE, |size| f32::from(size) / 2.0)
}

pub(crate) fn fragment_point_size(fragment: &TextFragment) -> f32 {
    point_size(fragment.size_half_points())
}

/// Apply the paragraph line spacing to a natural line height in pixels.
pub(crate) fn spaced_line_height(natural: f32, layout: &ParagraphLayout, zoom: f32) -> f32 {
    if layout.line == 0 {
        return natural;
    }
    match layout.line_rule {
        LineRule::Auto => natural * layout.line as f32 / 240.0,
        LineRule::AtLeast => natural.max(twips_to_pixels(layout.line as f32, zoom)),
        LineRule::Exact => twips_to_pixels(layout.line as f32, zoom),
    }
}

/// Paragraph geometry shared by the page plan and the renderer, in pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ParagraphBox {
    pub(crate) left: f32,
    pub(crate) width: f32,
    /// Extra indent of the first line.
    pub(crate) first_line: f32,
    /// Extra indent of every line but the first.
    pub(crate) hanging: f32,
}

impl ParagraphBox {
    pub(crate) fn new(layout: &ParagraphLayout, content_width: f32, zoom: f32) -> Self {
        let pixels = |twips: i32| twips_to_pixels(twips as f32, zoom);
        let indent = pixels(layout.left).max(0.0);
        let first = pixels(layout.first_line);
        // A list label is painted into the hanging space, so all text lines
        // start at the same place. Otherwise the first line itself starts there.
        let left = if first < 0.0 && layout.label.is_none() {
            (indent + first).max(0.0)
        } else {
            indent
        };
        let left = left.min((content_width - FRAGMENT_MIN_WIDTH).max(0.0));
        let width = (content_width - left - pixels(layout.right).max(0.0)).max(FRAGMENT_MIN_WIDTH);
        Self {
            left,
            width,
            first_line: first.clamp(0.0, width / 2.0),
            hanging: (indent - left).clamp(0.0, width / 2.0),
        }
    }

    pub(crate) fn wrap_width(&self) -> f32 {
        self.width - self.hanging
    }
}

pub(crate) fn estimated_paragraph_height(
    paragraph: &Paragraph,
    fonts: &[String],
    content_width: f32,
    zoom: f32,
) -> f32 {
    let layout = &paragraph.layout;
    let geometry = ParagraphBox::new(layout, content_width, zoom);
    let wrap_width = geometry.wrap_width();
    let line_height = |face: Option<&Face>, points: f32| {
        let natural = points * PIXELS_PER_POINT * zoom * face.map_or(1.33, |face| face.line);
        spaced_line_height(natural, layout, zoom)
    };
    if paragraph.fragments.is_empty() {
        let face = document_face(fonts, layout.mark.font);
        return line_height(face, point_size(layout.mark.size));
    }
    let mut total = 0.0;
    let mut x = geometry.first_line;
    let mut row = 0.0_f32;
    // The word being measured may span several runs.
    let mut word_width = 0.0;
    let mut word_height = 0.0_f32;
    for fragment in &paragraph.fragments {
        let face = document_face(fonts, fragment.style.font);
        let points = fragment_point_size(fragment);
        let em = points * PIXELS_PER_POINT * zoom;
        let height = line_height(face, points);
        let bold = fragment.visible_format().bold;
        if fragment.text.is_empty() {
            word_height = word_height.max(height);
        }
        for c in fragment.text.chars() {
            word_height = word_height.max(height);
            if c == '\n' {
                total += row.max(word_height);
                x = 0.0;
                row = 0.0;
                (word_width, word_height) = (0.0, height);
                continue;
            }
            let advance = advance_em(c, face, bold) * em;
            if c.is_whitespace() {
                // Trailing spaces hang beyond the edge instead of wrapping.
                x += word_width + advance;
                row = row.max(word_height);
                (word_width, word_height) = (0.0, 0.0);
                continue;
            }
            if x + word_width + advance > wrap_width {
                if x > 0.0 {
                    total += row;
                    x = 0.0;
                } else {
                    total += word_height;
                    word_width = 0.0;
                }
                row = 0.0;
            }
            word_width += advance;
        }
    }
    total + row.max(word_height)
}

/// Space before and after a block. Neighbours share the larger of the two.
pub(crate) fn paragraph_spacing(paragraph: &Paragraph, zoom: f32) -> (f32, f32) {
    let layout = &paragraph.layout;
    (
        twips_to_pixels(layout.before as f32, zoom),
        twips_to_pixels(layout.after as f32, zoom),
    )
}

pub(crate) fn block_spacing(block: &FlowBlock, model: &DocumentModel, zoom: f32) -> (f32, f32) {
    match block {
        FlowBlock::Paragraph(index) => paragraph_spacing(&model.paragraphs[*index], zoom),
        FlowBlock::Image { .. } => (0.0, 4.0 * zoom),
        FlowBlock::TableRow { .. } => (0.0, 0.0),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum FlowBlock {
    Paragraph(usize),
    Image {
        index: usize,
        size_pt: [f32; 2],
        page_break_after: bool,
    },
    TableRow {
        row: TableRow,
        grid_widths: Vec<u32>,
        column_count: usize,
    },
}

pub(crate) fn document_flow(model: &DocumentModel) -> Vec<FlowBlock> {
    let mut flow = Vec::new();
    for block in &model.blocks {
        match block {
            DocumentBlock::Paragraph(index) => flow.push(FlowBlock::Paragraph(*index)),
            DocumentBlock::Table { rows, grid_widths } => {
                let column_count = rows.iter().map(|row| row.cells.len()).max().unwrap_or(1);
                for row in rows {
                    flow.push(FlowBlock::TableRow {
                        row: row.clone(),
                        grid_widths: grid_widths.clone(),
                        column_count,
                    });
                }
            }
        }
    }
    flow
}

pub(crate) fn docx_image_size(image: &DocxImage, settings: print::PageSettings) -> [f32; 2] {
    let settings = settings.sanitized();
    let (native_width, native_height) = image
        .extent_emu
        .map(|(width, height)| (width as f32 / 12700.0, height as f32 / 12700.0))
        .or_else(|| {
            image::ImageReader::new(std::io::Cursor::new(&image.bytes))
                .with_guessed_format()
                .ok()?
                .into_dimensions()
                .ok()
                .map(|(width, height)| (width as f32 * 0.75, height as f32 * 0.75))
        })
        .unwrap_or((72.0, 72.0));
    let content_width = settings.printable_width_mm() * 72.0 / 25.4;
    // The GDI renderer reserves 30 printer units for the footer and 12 for
    // image spacing; keep the same physical limits in the screen page plan.
    let footer = if settings.print_page_numbers {
        21.6
    } else {
        0.0
    };
    let max_height = (settings.printable_height_mm() * 72.0 / 25.4 - footer - 8.64).max(1.0);
    let width = match settings.image_scale {
        print::ImageScale::OriginalSize => native_width.min(content_width),
        print::ImageScale::FitToWidth | print::ImageScale::CustomPercent => content_width,
    };
    let height = width * native_height / native_width.max(1.0);
    let scale = (max_height / height.max(1.0)).min(1.0);
    [width * scale, height * scale]
}

pub(crate) fn document_flow_with_images(
    model: &DocumentModel,
    images: &[DocxImage],
    settings: print::PageSettings,
) -> Vec<FlowBlock> {
    let mut flow = Vec::new();
    for block in document_flow(model) {
        let indexes = images
            .iter()
            .enumerate()
            .filter_map(|(index, image)| {
                let matches = match &block {
                    FlowBlock::Paragraph(paragraph) => *paragraph == image.paragraph_index,
                    FlowBlock::TableRow { row, .. } => row
                        .cells
                        .iter()
                        .any(|cell| cell.contains(&image.paragraph_index)),
                    FlowBlock::Image { .. } => false,
                };
                matches.then_some(index)
            })
            .collect::<Vec<_>>();
        let break_after = matches!(&block, FlowBlock::Paragraph(index) if model.paragraphs[*index].page_break_after);
        flow.push(block);
        for (position, index) in indexes.iter().copied().enumerate() {
            flow.push(FlowBlock::Image {
                index,
                size_pt: docx_image_size(&images[index], settings),
                page_break_after: break_after && position + 1 == indexes.len(),
            });
        }
    }
    flow
}

pub(crate) fn table_column_widths(
    content_width: f32,
    grid_widths: &[u32],
    column_count: usize,
    item_spacing: f32,
) -> Vec<f32> {
    let gaps = item_spacing * column_count.saturating_sub(1) as f32;
    let available_width = (content_width - gaps).max(FRAGMENT_MIN_WIDTH * column_count as f32);
    let weights: Vec<f32> = (0..column_count)
        .map(|index| grid_widths.get(index).copied().unwrap_or(1) as f32)
        .collect();
    let total_weight = weights.iter().sum::<f32>().max(1.0);
    weights
        .into_iter()
        .map(|weight| (available_width * weight / total_weight).max(FRAGMENT_MIN_WIDTH))
        .collect()
}

pub(crate) fn estimated_table_row_height(
    row: &TableRow,
    model: &DocumentModel,
    column_widths: &[f32],
    zoom: f32,
) -> f32 {
    row.cells
        .iter()
        .enumerate()
        .map(|(cell_index, cell)| {
            let cell_width = column_widths
                .get(cell_index)
                .copied()
                .unwrap_or(FRAGMENT_MIN_WIDTH);
            let mut previous_after = None;
            cell.iter().fold(0.0, |height, index| {
                let paragraph = &model.paragraphs[*index];
                let (before, after) = paragraph_spacing(paragraph, zoom);
                let gap = previous_after
                    .replace(after)
                    .map_or(0.0, |a: f32| a.max(before));
                height
                    + gap
                    + estimated_paragraph_height(
                        paragraph,
                        &model.fonts,
                        cell_width - 8.0 * zoom,
                        zoom,
                    )
            })
        })
        .fold(FRAGMENT_HEIGHT * zoom, f32::max)
        + 8.0 * zoom
}

pub(crate) fn estimated_block_height(
    block: &FlowBlock,
    model: &DocumentModel,
    content_width: f32,
    zoom: f32,
) -> f32 {
    match block {
        FlowBlock::Image { size_pt, .. } => size_pt[1] * PIXELS_PER_POINT * zoom,
        FlowBlock::Paragraph(index) => {
            estimated_paragraph_height(&model.paragraphs[*index], &model.fonts, content_width, zoom)
        }
        FlowBlock::TableRow {
            row,
            grid_widths,
            column_count,
        } => estimated_table_row_height(
            row,
            model,
            &table_column_widths(content_width, grid_widths, *column_count, 8.0 * zoom),
            zoom,
        ),
    }
}

pub(crate) fn paginate_blocks(
    blocks: &[FlowBlock],
    model: &DocumentModel,
    content_width: f32,
    content_height: f32,
    zoom: f32,
) -> Vec<Range<usize>> {
    if blocks.is_empty() {
        return std::iter::once(0..0).collect();
    }

    let mut pages = Vec::new();
    let mut page_start = 0;
    let mut used_height = 0.0;
    let mut previous_after = 0.0;
    for (index, block) in blocks.iter().enumerate() {
        let block_height = estimated_block_height(block, model, content_width, zoom);
        let (before, after) = block_spacing(block, model, zoom);
        let required_height = before.max(previous_after) + block_height;
        let break_before = matches!(
            block,
            FlowBlock::Paragraph(index) if model.paragraphs[*index].layout.page_break_before
        );
        let overflows = used_height > 0.0 && used_height + required_height > content_height;
        if index > page_start && (break_before || overflows) {
            pages.push(page_start..index);
            page_start = index;
            used_height = before + block_height;
        } else {
            used_height += required_height;
        }
        previous_after = after;
        let break_after = match block {
            FlowBlock::Paragraph(paragraph_index) => {
                model.paragraphs[*paragraph_index].page_break_after
                    && !matches!(blocks.get(index + 1), Some(FlowBlock::Image { .. }))
            }
            FlowBlock::Image {
                page_break_after, ..
            } => *page_break_after,
            FlowBlock::TableRow { .. } => false,
        };
        if index + 1 < blocks.len() && break_after {
            pages.push(page_start..index + 1);
            page_start = index + 1;
            used_height = 0.0;
            previous_after = 0.0;
        }
    }
    pages.push(page_start..blocks.len());
    pages
}

// DOCX preview and print share these approximate page boundaries.  This keeps
// explicit w:br page breaks and page order intact when the print pipeline turns
// the model into its platform-neutral PrintBlock manifest.
#[cfg(test)]
pub(crate) fn docx_page_ranges(
    model: &DocumentModel,
    settings: print::PageSettings,
    zoom: f32,
) -> Vec<Range<usize>> {
    docx_preview_plan(model, &[], settings, zoom).1
}

// Keep the flow list and its ranges together. The UI must obtain this plan
// after toolbar actions: an Open action can replace the active DOCX during the
// same egui frame, and ranges for the previous package must never index the
// new package's flow list.
pub(crate) fn docx_preview_plan(
    model: &DocumentModel,
    images: &[DocxImage],
    settings: print::PageSettings,
    zoom: f32,
) -> (Vec<FlowBlock>, Vec<Range<usize>>) {
    let settings = settings.sanitized();
    let pixels_per_mm = PIXELS_PER_POINT * 72.0 / 25.4;
    let content_width = settings.printable_width_mm() * pixels_per_mm * zoom;
    let footer = if settings.print_page_numbers {
        21.6 * PIXELS_PER_POINT
    } else {
        0.0
    };
    let content_height = (settings.printable_height_mm() * pixels_per_mm - footer) * zoom;
    let flow = document_flow_with_images(model, images, settings);
    let ranges = paginate_blocks(&flow, model, content_width, content_height, zoom);
    (flow, ranges)
}

// Print lays out the same formatted paragraphs with the printer's own metrics.
// Only page breaks written in the document are forced: repeating the screen
// estimate as well would leave nearly empty sheets when the two differ by a line.
pub(crate) fn docx_print_blocks(
    model: &DocumentModel,
    images: &[liteoffice::docx::DocxImage],
    settings: print::PageSettings,
) -> Vec<print::PrintBlock> {
    let mut blocks = Vec::new();
    let mut break_pending = false;
    for block in document_flow_with_images(model, images, settings) {
        let (printed, break_before, break_after) = match block {
            FlowBlock::Image {
                index,
                size_pt,
                page_break_after,
            } => (
                print::PrintBlock::SizedImage {
                    bytes: images[index].bytes.clone(),
                    width_pt: size_pt[0],
                    height_pt: size_pt[1],
                },
                false,
                page_break_after,
            ),
            FlowBlock::Paragraph(index) => {
                let paragraph = &model.paragraphs[index];
                let image_follows = images.iter().any(|image| image.paragraph_index == index);
                (
                    print::PrintBlock::Rich(print_paragraph(paragraph, &model.fonts)),
                    paragraph.layout.page_break_before,
                    paragraph.page_break_after && !image_follows,
                )
            }
            FlowBlock::TableRow { row, .. } => {
                let cells = row.cells.iter().map(|cell| {
                    cell.iter()
                        .filter_map(|index| model.paragraphs.get(*index))
                        .map(Paragraph::text)
                        .collect::<Vec<_>>()
                        .join("\n")
                });
                (print::PrintBlock::TableRow(cells.collect()), false, false)
            }
        };
        if (break_pending || break_before) && !blocks.is_empty() {
            blocks.push(print::PrintBlock::PageBreak);
        }
        break_pending = break_after;
        blocks.push(printed);
    }
    blocks
}

fn print_paragraph(paragraph: &Paragraph, fonts: &[String]) -> print::RichParagraph {
    let layout = &paragraph.layout;
    let points = |twips: i32| twips as f32 / 20.0;
    let font_name = |index| document_face(fonts, index).map(|face: &Face| face.name.to_owned());
    print::RichParagraph {
        runs: paragraph
            .fragments
            .iter()
            .map(|fragment| {
                let format = fragment.visible_format();
                print::RichRun {
                    text: fragment.text.clone(),
                    font: font_name(fragment.style.font),
                    size: fragment_point_size(fragment),
                    bold: format.bold,
                    italic: format.italic,
                    underline: format.underline,
                    strike: format.strike,
                    color: fragment.style.color,
                }
            })
            .collect(),
        alignment: paragraph.alignment,
        left: points(layout.left),
        right: points(layout.right),
        first_line: points(layout.first_line),
        before: points(layout.before as i32),
        after: points(layout.after as i32),
        line: layout.line,
        line_rule: layout.line_rule,
        label: layout.label.clone(),
        tabs: layout.tabs.iter().copied().map(points).collect(),
        mark_font: font_name(layout.mark.font),
        mark_size: point_size(layout.mark.size),
    }
}
