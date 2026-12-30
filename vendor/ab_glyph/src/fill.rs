//! Fills outlines, antialiased by exact area coverage.
//!
//! Every line adds its signed area to the pixels it crosses; the running sum
//! along a row is the coverage. Same-direction overlaps are clamped, which is
//! what the nonzero rule gives for font outlines.

use crate::{point, Curve, Point};

/// Largest distance between a curve and the lines drawn for it, in pixels.
const TOLERANCE: f32 = 0.02;

pub(crate) struct Canvas {
    width: usize,
    height: usize,
    /// Change of coverage at each pixel, `width + 2` per row.
    area: Vec<f32>,
}

impl Canvas {
    pub(crate) fn new(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            area: vec![0.0; (width + 2) * height],
        }
    }

    pub(crate) fn pixels(&self, mut pixel: impl FnMut(u32, u32, f32)) {
        for (y, row) in self.area.chunks_exact(self.width + 2).enumerate() {
            let mut sum = 0.0_f32;
            for (x, area) in row[..self.width].iter().enumerate() {
                sum += area;
                pixel(x as u32, y as u32, sum.abs().min(1.0));
            }
        }
    }

    pub(crate) fn fill(&mut self, curves: &[Curve]) {
        let mut start = Point::default();
        let mut current = start;
        for curve in curves {
            match *curve {
                Curve::Move(to) => {
                    self.line(current, start);
                    start = to;
                    current = to;
                }
                Curve::Line(to) => {
                    self.line(current, to);
                    current = to;
                }
                Curve::Quad(a, to) => {
                    let from = current;
                    let steps = steps(bend(from, a, to) / 4.0);
                    self.lines(&mut current, steps, |t| {
                        let s = 1.0 - t;
                        mix([(s * s, from), (2.0 * s * t, a), (t * t, to)])
                    });
                }
                Curve::Cubic(a, b, to) => {
                    let from = current;
                    let steps = steps(bend(from, a, b).max(bend(a, b, to)) * 0.75);
                    self.lines(&mut current, steps, |t| {
                        let s = 1.0 - t;
                        let (u, v) = (3.0 * s * s * t, 3.0 * s * t * t);
                        mix([(s * s * s, from), (u, a), (v, b), (t * t * t, to)])
                    });
                }
                Curve::Close => {
                    self.line(current, start);
                    current = start;
                }
            }
        }
        self.line(current, start);
    }

    fn lines(&mut self, current: &mut Point, steps: usize, at: impl Fn(f32) -> Point) {
        for step in 1..=steps {
            let next = at(step as f32 / steps as f32);
            self.line(*current, next);
            *current = next;
        }
    }

    fn line(&mut self, from: Point, to: Point) {
        let (width, height) = (self.width as f32, self.height as f32);
        let clamp = |p: Point| (p.x, p.y.clamp(0.0, height));
        let (mut top, mut bottom) = (clamp(from), clamp(to));
        let mut direction = 1.0;
        if top.1 > bottom.1 {
            std::mem::swap(&mut top, &mut bottom);
            direction = -1.0;
        }
        // Also leaves out coordinates that are not numbers.
        let falls = bottom.1 > top.1 && (top.0 + bottom.0).is_finite();
        if !falls {
            return;
        }
        let slope = (bottom.0 - top.0) / (bottom.1 - top.1);
        for y in top.1 as usize..(bottom.1.ceil() as usize).min(self.height) {
            let start = top.1.max(y as f32);
            let end = bottom.1.min((y + 1) as f32);
            let at = |y: f32| (top.0 + (y - top.1) * slope).clamp(0.0, width);
            let (a, b) = (at(start), at(end));
            let row = y * (self.width + 2);
            self.row_line(row, a.min(b), a.max(b), (end - start) * direction);
        }
    }

    /// A piece of a line within one row, `left <= right`, `height` signed.
    fn row_line(&mut self, row: usize, left: f32, right: f32, height: f32) {
        let first = left as usize;
        let last = (right.ceil() as usize).max(first + 1);
        // Area to the right of the line, within columns up to `x`.
        let covered = |x: f32| {
            if x >= right {
                x - (left + right) / 2.0
            } else if x > left {
                (x - left) * (x - left) / (2.0 * (right - left))
            } else {
                0.0
            }
        };
        let (mut area, mut coverage) = (0.0, 0.0);
        for column in first..last {
            let next = covered((column + 1) as f32);
            self.area[row + column] += (next - area - coverage) * height;
            coverage = next - area;
            area = next;
        }
        self.area[row + last] += (1.0 - coverage) * height;
    }
}

/// How far three control points are from being evenly spaced on a line.
fn bend(a: Point, b: Point, c: Point) -> f32 {
    (a.x - 2.0 * b.x + c.x).hypot(a.y - 2.0 * b.y + c.y)
}

fn steps(error: f32) -> usize {
    ((error / TOLERANCE).sqrt().ceil() as usize).clamp(1, 64)
}

fn mix<const N: usize>(points: [(f32, Point); N]) -> Point {
    let sum = |part: fn(&Point) -> f32| points.iter().map(|(k, p)| k * part(p)).sum();
    point(sum(|p| p.x), sum(|p| p.y))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn polygon(points: &[(f32, f32)]) -> Vec<Curve> {
        let mut curves: Vec<_> = points
            .iter()
            .map(|p| Curve::Line(point(p.0, p.1)))
            .collect();
        curves[0] = Curve::Move(point(points[0].0, points[0].1));
        curves
    }

    fn fill(curves: &[Curve], width: usize, height: usize) -> Vec<f32> {
        let mut canvas = Canvas::new(width, height);
        canvas.fill(curves);
        let mut pixels = Vec::new();
        canvas.pixels(|_, _, v| pixels.push((v * 1000.0).round() / 1000.0));
        pixels
    }

    #[test]
    fn coverage_is_the_exact_area() {
        let square = polygon(&[(0.5, 0.5), (1.5, 0.5), (1.5, 2.0), (0.5, 2.0)]);
        assert_eq!(fill(&square, 2, 2), [0.25, 0.25, 0.5, 0.5]);
        // Both directions, unclosed contours.
        let triangle = polygon(&[(0.0, 0.0), (2.0, 2.0), (0.0, 2.0)]);
        assert_eq!(fill(&triangle, 2, 2), [0.5, 0.0, 1.0, 0.5]);
        let triangle = polygon(&[(0.0, 0.0), (0.0, 2.0), (2.0, 2.0)]);
        assert_eq!(fill(&triangle, 2, 2), [0.5, 0.0, 1.0, 0.5]);
        // A flat slope crosses several columns in one row.
        let slope = polygon(&[(0.0, 1.0), (4.0, 0.0), (4.0, 1.0)]);
        assert_eq!(fill(&slope, 4, 1), [0.125, 0.375, 0.625, 0.875]);
    }

    #[test]
    fn holes_overlaps_and_the_edge_of_the_canvas() {
        let outer = polygon(&[(0.0, 0.0), (3.0, 0.0), (3.0, 3.0), (0.0, 3.0)]);
        let hole = polygon(&[(1.0, 1.0), (1.0, 2.0), (2.0, 2.0), (2.0, 1.0)]);
        let ring = fill(&[outer.clone(), hole].concat(), 3, 3);
        assert_eq!(ring, [1.0, 1.0, 1.0, 1.0, 0.0, 1.0, 1.0, 1.0, 1.0]);
        assert_eq!(fill(&[outer.clone(), outer].concat(), 3, 3), [1.0; 9]);
        let large = polygon(&[(-5.0, -5.0), (9.0, -5.0), (9.0, 9.0), (-5.0, 9.0)]);
        assert_eq!(fill(&large, 2, 2), [1.0; 4]);
        assert_eq!(fill(&[Curve::Move(point(f32::NAN, 0.0))], 1, 1), [0.0]);
    }

    #[test]
    fn curves_have_the_area_of_their_shape() {
        // A parabola covers two thirds of its box.
        let quad = [
            Curve::Move(point(0.0, 9.0)),
            Curve::Quad(point(6.0, -9.0), point(12.0, 9.0)),
        ];
        let area: f32 = fill(&quad, 12, 9).iter().sum();
        assert!((area - 72.0).abs() < 0.5, "{area}");
        let k = 5.522_848;
        let mut circle = vec![Curve::Move(point(20.0, 10.0))];
        for (a, b, c) in [
            ((20.0, 10.0 + k), (10.0 + k, 20.0), (10.0, 20.0)),
            ((10.0 - k, 20.0), (0.0, 10.0 + k), (0.0, 10.0)),
            ((0.0, 10.0 - k), (10.0 - k, 0.0), (10.0, 0.0)),
            ((10.0 + k, 0.0), (20.0, 10.0 - k), (20.0, 10.0)),
        ] {
            circle.push(Curve::Cubic(
                point(a.0, a.1),
                point(b.0, b.1),
                point(c.0, c.1),
            ));
        }
        let area: f32 = fill(&circle, 20, 20).iter().sum();
        assert!((area - 314.2).abs() < 1.5, "{area}");
    }
}
