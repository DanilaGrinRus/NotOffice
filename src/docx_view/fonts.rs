//! Maps document font names to installed Windows fonts, loaded on first use.
use eframe::egui;
use liteoffice::docx::{DocumentModel, RunFormat};
use std::path::Path;
use std::sync::Arc;

pub(crate) struct Face {
    pub(crate) name: &'static str,
    /// Lower-case names, including the metric-compatible free replacements.
    aliases: &'static [&'static str],
    /// Regular, bold, italic, bold italic.
    files: [&'static str; 4],
    /// Natural line height in ems.
    pub(crate) line: f32,
    /// Average glyph width relative to Times New Roman.
    pub(crate) width: f32,
}

const FACES: [Face; 11] = [
    Face {
        name: "Times New Roman",
        aliases: &["times new roman", "times", "liberation serif", "tinos"],
        files: ["times.ttf", "timesbd.ttf", "timesi.ttf", "timesbi.ttf"],
        line: 1.15,
        width: 1.0,
    },
    Face {
        name: "Arial",
        aliases: &["arial", "helvetica", "liberation sans", "arimo"],
        files: ["arial.ttf", "arialbd.ttf", "ariali.ttf", "arialbi.ttf"],
        line: 1.15,
        width: 1.04,
    },
    Face {
        name: "Calibri",
        aliases: &["calibri", "calibri light", "carlito", "aptos"],
        files: [
            "calibri.ttf",
            "calibrib.ttf",
            "calibrii.ttf",
            "calibriz.ttf",
        ],
        line: 1.221,
        width: 0.92,
    },
    Face {
        name: "Cambria",
        aliases: &["cambria", "cambria math", "caladea"],
        files: [
            "cambria.ttc",
            "cambriab.ttf",
            "cambriai.ttf",
            "cambriaz.ttf",
        ],
        line: 1.172,
        width: 1.02,
    },
    Face {
        name: "Courier New",
        aliases: &["courier new", "courier", "liberation mono", "cousine"],
        files: ["cour.ttf", "courbd.ttf", "couri.ttf", "courbi.ttf"],
        line: 1.133,
        width: 1.15,
    },
    Face {
        name: "Verdana",
        aliases: &["verdana"],
        files: [
            "verdana.ttf",
            "verdanab.ttf",
            "verdanai.ttf",
            "verdanaz.ttf",
        ],
        line: 1.215,
        width: 1.15,
    },
    Face {
        name: "Georgia",
        aliases: &["georgia"],
        files: [
            "georgia.ttf",
            "georgiab.ttf",
            "georgiai.ttf",
            "georgiaz.ttf",
        ],
        line: 1.136,
        width: 1.08,
    },
    Face {
        name: "Tahoma",
        aliases: &["tahoma"],
        files: ["tahoma.ttf", "tahomabd.ttf", "tahoma.ttf", "tahomabd.ttf"],
        line: 1.207,
        width: 1.01,
    },
    Face {
        name: "Trebuchet MS",
        aliases: &["trebuchet ms"],
        files: ["trebuc.ttf", "trebucbd.ttf", "trebucit.ttf", "trebucbi.ttf"],
        line: 1.161,
        width: 0.99,
    },
    Face {
        name: "Segoe UI",
        aliases: &["segoe ui"],
        files: [
            "segoeui.ttf",
            "segoeuib.ttf",
            "segoeuii.ttf",
            "segoeuiz.ttf",
        ],
        line: 1.33,
        width: 1.0,
    },
    Face {
        name: "Consolas",
        aliases: &["consolas"],
        files: [
            "consola.ttf",
            "consolab.ttf",
            "consolai.ttf",
            "consolaz.ttf",
        ],
        line: 1.171,
        width: 1.06,
    },
];

/// Windows need not be on drive C.
pub(crate) fn system_fonts() -> std::path::PathBuf {
    let windows = std::env::var_os("SystemRoot").or_else(|| std::env::var_os("windir"));
    Path::new(&windows.unwrap_or_else(|| r"C:\Windows".into())).join("Fonts")
}

/// Unknown fonts fall back to a serif or sans-serif face, never to nothing.
pub(crate) fn face(name: &str) -> &'static Face {
    let name = name.trim().to_lowercase();
    let known = FACES
        .iter()
        .find(|face| face.aliases.contains(&name.as_str()));
    known.unwrap_or(if name.contains("sans") || name.contains("gothic") {
        &FACES[1]
    } else {
        &FACES[0]
    })
}

pub(crate) fn document_face(fonts: &[String], index: Option<u16>) -> Option<&'static Face> {
    fonts
        .get(usize::from(index?))
        .map(|name| face(name.as_str()))
}

fn style_index(format: RunFormat) -> usize {
    usize::from(format.bold) + 2 * usize::from(format.italic)
}

fn family_key(face: &Face, style: usize) -> String {
    format!("docx/{}/{style}", face.name)
}

/// Font family to lay text out with, and whether italics must be synthesised.
/// Falls back to the interface font until the document font is available.
pub(crate) fn family(
    ctx: &egui::Context,
    face: Option<&Face>,
    format: RunFormat,
) -> (egui::FontFamily, bool) {
    if let Some(face) = face {
        let family = egui::FontFamily::Name(Arc::from(family_key(face, style_index(format))));
        let ready = ctx.fonts(|fonts| {
            let fonts = fonts.lock();
            fonts.fonts.definitions().families.contains_key(&family)
        });
        if ready {
            // Tahoma ships without an italic file.
            return (family, format.italic && face.name == "Tahoma");
        }
    }
    let family = if format.bold {
        crate::ui_theme::heading_family(ctx)
    } else {
        egui::FontFamily::Proportional
    };
    (family, format.italic)
}

/// Load the faces this document uses. Only missing ones are read from disk.
pub(crate) fn ensure_document_fonts(ctx: &egui::Context, model: &DocumentModel) {
    // Before that point egui still holds its built-in definitions, and
    // extending those would discard the interface fonts.
    if model.fonts.is_empty() || !crate::ui_theme::fonts_ready(ctx) {
        return;
    }
    let mut used = [[false; 4]; FACES.len()];
    let mut mark = |font: Option<u16>, format: RunFormat| {
        if let Some(face) = document_face(&model.fonts, font) {
            let index = FACES.iter().position(|known| known.name == face.name);
            used[index.unwrap_or(0)][style_index(format)] = true;
        }
    };
    for paragraph in &model.paragraphs {
        if paragraph.layout.label.is_some() {
            mark(paragraph.layout.mark.font, paragraph.layout.mark.format);
        }
        for fragment in &paragraph.fragments {
            mark(fragment.style.font, fragment.visible_format());
        }
    }
    let attempted_id = egui::Id::new("docx-fonts-attempted");
    let mut attempted = ctx
        .data(|data| data.get_temp::<[[bool; 4]; FACES.len()]>(attempted_id))
        .unwrap_or_default();
    let mut definitions = None;
    for (face_index, face) in FACES.iter().enumerate() {
        for style in 0..4 {
            if !used[face_index][style] || attempted[face_index][style] {
                continue;
            }
            attempted[face_index][style] = true;
            let path = system_fonts().join(face.files[style]);
            let Ok(bytes) = std::fs::read(path) else {
                continue;
            };
            let definitions: &mut egui::FontDefinitions = definitions
                .get_or_insert_with(|| ctx.fonts(|fonts| fonts.lock().fonts.definitions().clone()));
            let key = family_key(face, style);
            definitions
                .font_data
                .insert(key.clone(), egui::FontData::from_owned(bytes));
            let mut stack = vec![key.clone()];
            if let Some(fallback) = definitions.families.get(&egui::FontFamily::Proportional) {
                stack.extend(fallback.iter().cloned());
            }
            definitions
                .families
                .insert(egui::FontFamily::Name(Arc::from(key)), stack);
        }
    }
    ctx.data_mut(|data| data.insert_temp(attempted_id, attempted));
    if let Some(definitions) = definitions {
        ctx.set_fonts(definitions);
        ctx.request_repaint();
    }
}

/// Times New Roman advance widths in thousandths of an em: ASCII from space,
/// then А–я. Used to plan pages without depending on zoom or screen rounding.
const ADVANCES: [u16; 159] = [
    250, 333, 408, 500, 500, 833, 778, 180, 333, 333, 500, 564, 250, 333, 250, 278, 500, 500, 500,
    500, 500, 500, 500, 500, 500, 500, 278, 278, 564, 564, 564, 444, 921, 722, 667, 667, 722, 611,
    556, 722, 722, 333, 389, 722, 611, 889, 722, 722, 556, 722, 667, 556, 611, 722, 722, 944, 722,
    722, 611, 333, 278, 333, 469, 500, 333, 444, 500, 444, 500, 444, 333, 500, 500, 278, 278, 500,
    278, 778, 500, 500, 500, 500, 333, 389, 278, 500, 500, 722, 500, 500, 444, 480, 200, 480, 541,
    722, 574, 667, 578, 682, 611, 896, 501, 722, 722, 667, 678, 889, 722, 722, 722, 556, 667, 611,
    708, 790, 722, 722, 650, 1009, 1009, 706, 872, 574, 660, 1028, 667, 444, 509, 472, 410, 509,
    444, 691, 395, 535, 535, 486, 499, 633, 535, 500, 535, 500, 444, 437, 500, 648, 500, 535, 503,
    770, 770, 517, 672, 456, 429, 747, 460,
];

pub(crate) fn advance_em(c: char, face: Option<&Face>, bold: bool) -> f32 {
    let code = c as usize;
    let advance = match code {
        0x20..=0x7e => ADVANCES[code - 0x20],
        0x410..=0x44f => ADVANCES[95 + code - 0x410],
        0x09 => 1_000,
        _ => 500,
    };
    let bold = if bold { 1.05 } else { 1.0 };
    f32::from(advance) / 1000.0 * face.map_or(1.0, |face| face.width) * bold
}
