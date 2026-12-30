//! The part of `ab_glyph` that epaint uses: glyph ids, metrics, kerning and
//! antialiased outlines. Font files are read by `skrifa`.
#![forbid(unsafe_code)]

mod fill;
mod kern;

use std::sync::Arc;

use skrifa::{
    instance::{LocationRef, Size},
    outline::{DrawSettings, OutlinePen},
    MetadataProvider as _,
};

use fill::Canvas;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GlyphId(pub u16);

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Point {
    pub x: f32,
    pub y: f32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub min: Point,
    pub max: Point,
}

impl Rect {
    pub fn width(&self) -> f32 {
        self.max.x - self.min.x
    }

    pub fn height(&self) -> f32 {
        self.max.y - self.min.y
    }
}

/// Not used for drawing: epaint passes the scale to [`OutlinedGlyph::new`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PxScale {
    pub x: f32,
    pub y: f32,
}

impl From<f32> for PxScale {
    fn from(scale: f32) -> Self {
        Self { x: scale, y: scale }
    }
}

/// Pixels per font unit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PxScaleFactor {
    pub horizontal: f32,
    pub vertical: f32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Glyph {
    pub id: GlyphId,
    pub scale: PxScale,
    pub position: Point,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InvalidFont;

impl std::fmt::Display for InvalidFont {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("InvalidFont")
    }
}

impl std::error::Error for InvalidFont {}

#[derive(Clone)]
enum Bytes {
    Static(&'static [u8]),
    Shared(Arc<Vec<u8>>),
}

/// A checked font file with the values that every line of text needs.
#[derive(Clone)]
pub struct FontArc {
    bytes: Bytes,
    index: u32,
    units_per_em: f32,
    ascent: f32,
    descent: f32,
    line_gap: f32,
    kerning: Arc<kern::Pairs>,
}

/// Font in a byte slice. Convert it to a [`FontArc`] to use it.
pub struct FontRef(FontArc);

/// Font in a vector. Convert it to a [`FontArc`] to use it.
pub struct FontVec(FontArc);

impl FontRef {
    pub fn try_from_slice_and_index(data: &'static [u8], index: u32) -> Result<Self, InvalidFont> {
        FontArc::new(Bytes::Static(data), index).map(Self)
    }
}

impl FontVec {
    pub fn try_from_vec_and_index(data: Vec<u8>, index: u32) -> Result<Self, InvalidFont> {
        FontArc::new(Bytes::Shared(Arc::new(data)), index).map(Self)
    }
}

impl From<FontRef> for FontArc {
    fn from(font: FontRef) -> Self {
        font.0
    }
}

impl From<FontVec> for FontArc {
    fn from(font: FontVec) -> Self {
        font.0
    }
}

impl std::fmt::Debug for FontArc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FontArc")
    }
}

impl FontArc {
    fn new(bytes: Bytes, index: u32) -> Result<Self, InvalidFont> {
        let mut font = Self {
            bytes,
            index,
            units_per_em: 0.0,
            ascent: 0.0,
            descent: 0.0,
            line_gap: 0.0,
            kerning: Default::default(),
        };
        let file = font.file().ok_or(InvalidFont)?;
        let metrics = file.metrics(Size::unscaled(), LocationRef::default());
        if metrics.units_per_em == 0 {
            return Err(InvalidFont);
        }
        let kerning = Arc::new(kern::Pairs::read(&file));
        font.units_per_em = f32::from(metrics.units_per_em);
        font.ascent = metrics.ascent;
        font.descent = metrics.descent;
        font.line_gap = metrics.leading;
        font.kerning = kerning;
        Ok(font)
    }

    /// Only reads the table directory, so it is cheap to repeat.
    fn file(&self) -> Option<skrifa::FontRef<'_>> {
        let bytes = match &self.bytes {
            Bytes::Static(bytes) => bytes,
            Bytes::Shared(bytes) => bytes.as_slice(),
        };
        skrifa::FontRef::from_index(bytes, self.index).ok()
    }
}

pub trait Font {
    fn units_per_em(&self) -> Option<f32>;
    fn ascent_unscaled(&self) -> f32;
    fn descent_unscaled(&self) -> f32;
    fn line_gap_unscaled(&self) -> f32;
    /// 0 when the font does not have the character.
    fn glyph_id(&self, character: char) -> GlyphId;
    fn h_advance_unscaled(&self, id: GlyphId) -> f32;
    fn kern_unscaled(&self, first: GlyphId, second: GlyphId) -> f32;
    fn outline(&self, id: GlyphId) -> Option<Outline>;
    fn codepoint_ids(&self) -> std::vec::IntoIter<(GlyphId, char)>;
}

impl Font for FontArc {
    fn units_per_em(&self) -> Option<f32> {
        Some(self.units_per_em)
    }

    fn ascent_unscaled(&self) -> f32 {
        self.ascent
    }

    fn descent_unscaled(&self) -> f32 {
        self.descent
    }

    fn line_gap_unscaled(&self) -> f32 {
        self.line_gap
    }

    fn glyph_id(&self, character: char) -> GlyphId {
        let id = self.file().and_then(|file| file.charmap().map(character));
        GlyphId(id.and_then(|id| id.to_u32().try_into().ok()).unwrap_or(0))
    }

    fn h_advance_unscaled(&self, id: GlyphId) -> f32 {
        self.file()
            .and_then(|file| {
                file.glyph_metrics(Size::unscaled(), LocationRef::default())
                    .advance_width(skrifa::GlyphId::from(id.0))
            })
            .unwrap_or(0.0)
    }

    fn kern_unscaled(&self, first: GlyphId, second: GlyphId) -> f32 {
        self.kerning.get(first.0, second.0)
    }

    fn outline(&self, id: GlyphId) -> Option<Outline> {
        let file = self.file()?;
        let glyph = file.outline_glyphs().get(skrifa::GlyphId::from(id.0))?;
        let mut outline = Outline {
            bounds: Rect {
                min: point(f32::MAX, f32::MAX),
                max: point(f32::MIN, f32::MIN),
            },
            curves: Vec::new(),
        };
        let settings = DrawSettings::unhinted(Size::unscaled(), LocationRef::default());
        glyph.draw(settings, &mut outline).ok()?;
        let bounds = outline.bounds;
        (bounds.min.x < bounds.max.x && bounds.min.y < bounds.max.y).then_some(outline)
    }

    fn codepoint_ids(&self) -> std::vec::IntoIter<(GlyphId, char)> {
        let characters = self.file().map_or_else(Vec::new, |file| {
            file.charmap()
                .mappings()
                .filter_map(|(code, id)| {
                    let id = u16::try_from(id.to_u32()).ok().filter(|id| *id != 0)?;
                    Some((GlyphId(id), char::from_u32(code)?))
                })
                .collect()
        });
        characters.into_iter()
    }
}

#[derive(Clone, Copy, Debug)]
enum Curve {
    Move(Point),
    Line(Point),
    Quad(Point, Point),
    Cubic(Point, Point, Point),
    Close,
}

fn point(x: f32, y: f32) -> Point {
    Point { x, y }
}

/// Curves in font units, y pointing up.
#[derive(Clone, Debug)]
pub struct Outline {
    bounds: Rect,
    curves: Vec<Curve>,
}

impl Outline {
    fn include(&mut self, x: f32, y: f32) -> Point {
        let (min, max) = (&mut self.bounds.min, &mut self.bounds.max);
        *min = point(min.x.min(x), min.y.min(y));
        *max = point(max.x.max(x), max.y.max(y));
        point(x, y)
    }
}

impl OutlinePen for Outline {
    fn move_to(&mut self, x: f32, y: f32) {
        let to = self.include(x, y);
        self.curves.push(Curve::Move(to));
    }

    fn line_to(&mut self, x: f32, y: f32) {
        let to = self.include(x, y);
        self.curves.push(Curve::Line(to));
    }

    fn quad_to(&mut self, cx: f32, cy: f32, x: f32, y: f32) {
        let control = self.include(cx, cy);
        let to = self.include(x, y);
        self.curves.push(Curve::Quad(control, to));
    }

    fn curve_to(&mut self, ax: f32, ay: f32, bx: f32, by: f32, x: f32, y: f32) {
        let first = self.include(ax, ay);
        let second = self.include(bx, by);
        let to = self.include(x, y);
        self.curves.push(Curve::Cubic(first, second, to));
    }

    fn close(&mut self) {
        self.curves.push(Curve::Close);
    }
}

pub struct OutlinedGlyph {
    bounds: Rect,
    curves: Vec<Curve>,
}

impl OutlinedGlyph {
    /// Scale to pixels, y pointing down, relative to the corner of the bounds.
    pub fn new(glyph: Glyph, outline: Outline, scale: PxScaleFactor) -> Self {
        let place = |p: Point| {
            point(
                glyph.position.x + p.x * scale.horizontal,
                glyph.position.y - p.y * scale.vertical,
            )
        };
        let Rect { min, max } = outline.bounds;
        let (top_left, bottom_right) = (place(point(min.x, max.y)), place(point(max.x, min.y)));
        let min = point(top_left.x.floor(), top_left.y.floor());
        let max = point(bottom_right.x.ceil(), bottom_right.y.ceil());
        let place = |p| {
            let p = place(p);
            point(p.x - min.x, p.y - min.y)
        };
        let curves = outline.curves.into_iter().map(|curve| match curve {
            Curve::Move(p) => Curve::Move(place(p)),
            Curve::Line(p) => Curve::Line(place(p)),
            Curve::Quad(a, p) => Curve::Quad(place(a), place(p)),
            Curve::Cubic(a, b, p) => Curve::Cubic(place(a), place(b), place(p)),
            Curve::Close => Curve::Close,
        });
        Self {
            bounds: Rect { min, max },
            curves: curves.collect(),
        }
    }

    pub fn px_bounds(&self) -> Rect {
        self.bounds
    }

    /// Call `pixel` with column, row and coverage from 0 to 1.
    pub fn draw(&self, pixel: impl FnMut(u32, u32, f32)) {
        let size = (self.bounds.width() as usize, self.bounds.height() as usize);
        let mut canvas = Canvas::new(size.0, size.1);
        canvas.fill(&self.curves);
        canvas.pixels(pixel);
    }
}
