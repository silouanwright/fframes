//! Measures how well text stands out from what is drawn behind it: the WCAG contrast ratio
//! between the rendered letters and the pixels around them. Text can pass every layout check
//! and still be unreadable over bright or busy footage.
//!
//! The letters are found by filling the outlines of every text node of the frame, so other text
//! never counts as background. The text's colour is the median of the pixels well inside its
//! letters, as drawn (opacity and blending included). The background is every pixel within a
//! small margin of the text's box that is not on or right next to a letter, so a caption box,
//! an outline or a shadow counts in the text's favour. The reported ratio is the one that the
//! worst [`WORST_SHARE`] of those background pixels reach.
use super::RgbaFrame;
use super::preview::fit_transform;
use serde::Serialize;
use usvgr::tiny_skia_path::{PathSegment, Point};

/// Share of the background pixels, the least contrasting ones, that may fall below the ratio
/// the text is reported with.
pub const WORST_SHARE: f32 = 0.1;
/// WCAG 2 minimum contrast for large text, which captions and titles usually are.
pub const MIN_RATIO: f32 = 3.;

/// The contrast of one text node in a rendered frame.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TextContrast {
    pub text: String,
    /// The text's box in the pixels of the rendered frame: x, y, width, height.
    pub bbox: [f32; 4],
    /// WCAG contrast ratio (1-21) between the letters and the worst [`WORST_SHARE`] of the
    /// pixels around them.
    pub ratio: f32,
    /// Relative luminance (0-1) of the letters.
    pub text_luminance: f32,
    /// Relative luminance (0-1) of the background at that ratio.
    pub background_luminance: f32,
}

/// WCAG 2 relative luminance of an sRGB colour.
pub fn relative_luminance(rgb: [u8; 3]) -> f32 {
    let channel = |c: u8| {
        let c = f32::from(c) / 255.;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(rgb[0]) + 0.7152 * channel(rgb[1]) + 0.0722 * channel(rgb[2])
}

/// WCAG 2 contrast ratio of two relative luminances.
pub fn contrast_ratio(a: f32, b: f32) -> f32 {
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// One line segment of a flattened outline, in pixels.
type Edge = (Point, Point);

/// Collects the edges of every text outline under `group` that is drawn.
fn text_edges(group: &usvgr::Group, fit: usvgr::Transform, texts: &mut Vec<(String, [f32; 4], Vec<Edge>)>) {
    for node in group.children() {
        match node {
            usvgr::Node::Group(group) if group.opacity().get() > 0. => {
                text_edges(group, fit, texts);
            }
            usvgr::Node::Text(text) => {
                let content = text
                    .chunks()
                    .iter()
                    .map(usvgr::TextChunk::text)
                    .collect::<Vec<_>>()
                    .join(" ");
                let mut edges = Vec::new();
                outline_edges(text.flattened(), fit, &mut edges);
                if edges.is_empty() {
                    continue;
                }
                let bbox = text.abs_bounding_box();
                let mut corners = [
                    Point::from_xy(bbox.left(), bbox.top()),
                    Point::from_xy(bbox.right(), bbox.bottom()),
                ];
                fit.map_points(&mut corners);
                texts.push((
                    content,
                    [
                        corners[0].x,
                        corners[0].y,
                        corners[1].x - corners[0].x,
                        corners[1].y - corners[0].y,
                    ],
                    edges,
                ));
            }
            _ => {}
        }
    }
}

/// Flattens the filled outlines under `group` into line segments.
fn outline_edges(group: &usvgr::Group, fit: usvgr::Transform, edges: &mut Vec<Edge>) {
    for node in group.children() {
        match node {
            usvgr::Node::Group(group) => outline_edges(group, fit, edges),
            usvgr::Node::Path(path) if path.fill().is_some() => {
                let transform = path.abs_transform().post_concat(fit);
                let map = |p: Point| {
                    let mut p = [p];
                    transform.map_points(&mut p);
                    p[0]
                };
                let (mut start, mut last) = (Point::zero(), Point::zero());
                for segment in path.data().segments() {
                    match segment {
                        PathSegment::MoveTo(p) => {
                            start = map(p);
                            last = start;
                        }
                        PathSegment::LineTo(p) => {
                            let p = map(p);
                            edges.push((last, p));
                            last = p;
                        }
                        PathSegment::QuadTo(c, p) => {
                            let (c, p) = (map(c), map(p));
                            let from = last;
                            for i in 1..=8 {
                                let t = i as f32 / 8.;
                                let u = 1. - t;
                                let q = Point::from_xy(
                                    u * u * from.x + 2. * u * t * c.x + t * t * p.x,
                                    u * u * from.y + 2. * u * t * c.y + t * t * p.y,
                                );
                                edges.push((last, q));
                                last = q;
                            }
                        }
                        PathSegment::CubicTo(c1, c2, p) => {
                            let (c1, c2, p) = (map(c1), map(c2), map(p));
                            let from = last;
                            for i in 1..=12 {
                                let t = i as f32 / 12.;
                                let u = 1. - t;
                                let (a, b, c, d) = (u * u * u, 3. * u * u * t, 3. * u * t * t, t * t * t);
                                let q = Point::from_xy(
                                    a * from.x + b * c1.x + c * c2.x + d * p.x,
                                    a * from.y + b * c1.y + c * c2.y + d * p.y,
                                );
                                edges.push((last, q));
                                last = q;
                            }
                        }
                        PathSegment::Close => {
                            if last != start {
                                edges.push((last, start));
                            }
                            last = start;
                        }
                    }
                }
                if last != start {
                    edges.push((last, start));
                }
            }
            _ => {}
        }
    }
}

/// Marks the pixels whose centre is inside the outlines (non-zero winding).
fn fill_mask(edges: &[Edge], mask: &mut [bool], width: usize, height: usize) {
    let (mut top, mut bottom) = (f32::INFINITY, f32::NEG_INFINITY);
    for (a, b) in edges {
        top = top.min(a.y.min(b.y));
        bottom = bottom.max(a.y.max(b.y));
    }
    let rows = (top.floor().max(0.) as usize)..(bottom.ceil().max(0.) as usize).min(height);
    let mut crossings: Vec<(f32, i32)> = Vec::new();
    for row in rows {
        let y = row as f32 + 0.5;
        crossings.clear();
        for (a, b) in edges {
            if (a.y <= y) != (b.y <= y) {
                let x = a.x + (y - a.y) / (b.y - a.y) * (b.x - a.x);
                crossings.push((x, if b.y > a.y { 1 } else { -1 }));
            }
        }
        crossings.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut winding = 0;
        for pair in crossings.windows(2) {
            winding += pair[0].1;
            if winding != 0 {
                let from = (pair[0].0 - 0.5).ceil().max(0.) as usize;
                let to = ((pair[1].0 - 0.5).ceil().max(0.) as usize).min(width);
                for x in from..to {
                    mask[row * width + x] = true;
                }
            }
        }
    }
}

/// The boxes `(x, y, width, height)` of every drawn text node of `tree` in the pixels of a
/// `width`x`height` rendering of it.
pub fn text_boxes(tree: &usvgr::Tree, width: u32, height: u32) -> Vec<[f32; 4]> {
    let mut texts = Vec::new();
    text_edges(tree.root(), fit_transform(tree, width, height), &mut texts);
    texts.into_iter().map(|(_, bbox, _)| bbox).collect()
}

/// Measures every drawn text node of `tree` in `pixels`, the frame rendered from it.
pub fn measure_text_contrast(tree: &usvgr::Tree, pixels: &RgbaFrame) -> Vec<TextContrast> {
    let (width, height) = (pixels.width as usize, pixels.height as usize);
    let fit = fit_transform(tree, pixels.width, pixels.height);
    let mut texts = Vec::new();
    text_edges(tree.root(), fit, &mut texts);
    if texts.is_empty() {
        return Vec::new();
    }

    let mut letters = vec![false; width * height];
    for (_, _, edges) in &texts {
        fill_mask(edges, &mut letters, width, height);
    }
    let at = |x: usize, y: usize| letters[y * width + x];
    // Whether any pixel within `r` of (x, y) is (or, with `all`, every pixel is) on a letter.
    let near = |x: usize, y: usize, r: usize, all: bool| {
        let (x0, x1) = (x.saturating_sub(r), (x + r).min(width - 1));
        let (y0, y1) = (y.saturating_sub(r), (y + r).min(height - 1));
        let mut cells = (y0..=y1).flat_map(|yy| (x0..=x1).map(move |xx| (xx, yy)));
        if all {
            cells.all(|(xx, yy)| at(xx, yy))
        } else {
            cells.any(|(xx, yy)| at(xx, yy))
        }
    };
    let luminance = |x: usize, y: usize| {
        let i = (y * width + x) * 4;
        relative_luminance([pixels.pixels[i], pixels.pixels[i + 1], pixels.pixels[i + 2]])
    };

    let mut results = Vec::new();
    for (text, bbox, _) in texts {
        let [bx, by, bw, bh] = bbox;
        if bw < 1. || bh < 1. {
            continue;
        }
        let pad = (bh * 0.2).clamp(2., 12.);
        let left = (bx - pad).floor().max(0.) as usize;
        let top = (by - pad).floor().max(0.) as usize;
        let right = ((bx + bw + pad).ceil().max(0.) as usize).min(width);
        let bottom = ((by + bh + pad).ceil().max(0.) as usize).min(height);
        if left >= right || top >= bottom {
            continue;
        }
        // Thin letters at a small scale have no inner pixels; their edge pixels are the best
        // estimate then.
        let mut inside: Vec<f32> = Vec::new();
        let mut on: Vec<f32> = Vec::new();
        let mut around: Vec<f32> = Vec::new();
        for y in top..bottom {
            for x in left..right {
                if at(x, y) {
                    on.push(luminance(x, y));
                    if near(x, y, 1, true) {
                        inside.push(luminance(x, y));
                    }
                } else if !near(x, y, 2, false) {
                    around.push(luminance(x, y));
                }
            }
        }
        let letters = if inside.len() >= 8 { inside } else { on };
        if letters.is_empty() || around.is_empty() {
            continue;
        }
        let text_luminance = median(letters);
        let mut ratios: Vec<(f32, f32)> = around
            .into_iter()
            .map(|l| (contrast_ratio(text_luminance, l), l))
            .collect();
        ratios.sort_by(|a, b| a.0.total_cmp(&b.0));
        let (ratio, background_luminance) =
            ratios[((ratios.len() - 1) as f32 * WORST_SHARE).round() as usize];
        results.push(TextContrast {
            text,
            bbox,
            ratio,
            text_luminance,
            background_luminance,
        });
    }
    results
}

fn median(mut values: Vec<f32>) -> f32 {
    values.sort_by(f32::total_cmp);
    values[values.len() / 2]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wcag_reference_values() {
        assert_eq!(relative_luminance([255, 255, 255]), 1.);
        assert_eq!(relative_luminance([0, 0, 0]), 0.);
        assert!((contrast_ratio(1., 0.) - 21.).abs() < 1e-4);
        // #767676 on white is the classic 4.54:1.
        let grey = relative_luminance([0x76, 0x76, 0x76]);
        assert!((contrast_ratio(1., grey) - 4.54).abs() < 0.01, "{grey}");
    }

    #[cfg(feature = "cpu_renderer")]
    fn render(svg: &str) -> (usvgr::Tree, RgbaFrame) {
        use crate::renderer::FrameRenderer;
        let mut fontdb = usvgr::fontdb::Database::new();
        fontdb
            .load_font_file(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../cargo-fframes/templates/DMSans-Medium.ttf"
            ))
            .expect("the scaffolder's font is part of the repository");
        let options = usvgr::Options {
            font_family: "DM Sans".to_owned(),
            ..Default::default()
        };
        let tree = usvgr::Tree::from_str(svg, &options, &fontdb).unwrap();
        let pixels = crate::CpuFrameRenderer::default()
            .render_tree(&tree, crate::Color::rgb(0, 0, 0), 400, 100)
            .unwrap();
        (tree, pixels)
    }

    #[cfg(feature = "cpu_renderer")]
    #[test]
    fn white_text_over_a_bright_picture_is_faint_and_in_a_dark_box_is_not() {
        let (tree, pixels) = render(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="400" height="100">
                <rect width="400" height="100" fill="#e8e4d8" />
                <text x="20" y="65" font-size="48" fill="#ffffff">Byzantium</text>
            </svg>"##,
        );
        let measured = measure_text_contrast(&tree, &pixels);
        assert_eq!(measured.len(), 1, "{measured:?}");
        assert_eq!(measured[0].text, "Byzantium");
        assert!(measured[0].ratio < 1.5, "{measured:?}");
        assert!(measured[0].text_luminance > 0.95, "{measured:?}");

        let (tree, pixels) = render(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="400" height="100">
                <rect width="400" height="100" fill="#e8e4d8" />
                <rect x="4" y="4" width="300" height="92" rx="16" fill="#000000" fill-opacity="0.6" />
                <text x="20" y="65" font-size="48" fill="#ffffff">Byzantium</text>
            </svg>"##,
        );
        let measured = measure_text_contrast(&tree, &pixels);
        assert_eq!(measured.len(), 1, "{measured:?}");
        assert!(measured[0].ratio >= MIN_RATIO, "{measured:?}");
    }

    #[test]
    fn fills_a_square_outline() {
        let p = |x, y| Point::from_xy(x, y);
        let square = [
            (p(2., 2.), p(6., 2.)),
            (p(6., 2.), p(6., 6.)),
            (p(6., 6.), p(2., 6.)),
            (p(2., 6.), p(2., 2.)),
        ];
        let mut mask = vec![false; 64];
        fill_mask(&square, &mut mask, 8, 8);
        let filled: Vec<(usize, usize)> = (0..64).filter(|i| mask[*i]).map(|i| (i % 8, i / 8)).collect();
        assert_eq!(filled.len(), 16);
        assert!(filled.iter().all(|&(x, y)| (2..6).contains(&x) && (2..6).contains(&y)));
    }
}
