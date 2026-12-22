//! Writes positioned notation as SVG.

use std::fmt::Write;

use kurbo::{BezPath, PathEl};

use super::font::font_cache;
use super::ir::{EngravingBounds, EngravingElement, engraving_bounds};

/// A standalone SVG document of `elements` with `margin` around them.
pub fn to_svg(elements: &[EngravingElement], margin: f64, color: &str) -> String {
    to_svg_in(elements, &engraving_bounds(elements, margin), color)
}

/// A standalone SVG document showing the area `bounds` describes.
pub fn to_svg_in(elements: &[EngravingElement], bounds: &EngravingBounds, color: &str) -> String {
    let EngravingBounds { width, height, origin_x, origin_y } = bounds;
    let mut svg = String::with_capacity(512 + elements.len() * 160);
    writeln!(
        svg,
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="{origin_x:.3} {origin_y:.3} {width:.3} {height:.3}" width="{width:.3}" height="{height:.3}">"#,
    ).expect("writing to a String");
    write_elements(&mut svg, elements, color);
    svg.push_str("</svg>\n");
    svg
}

/// Append notation inside an existing SVG coordinate system.
pub fn write_elements(svg: &mut String, elements: &[EngravingElement], color: &str) {
    let font = font_cache();
    let color = escape_xml(color);
    for elem in elements {
        match elem {
            EngravingElement::Glyph { codepoint, x, y, scale } => {
                let d = font.glyph_path(*codepoint)
                    .unwrap_or_else(|| panic!("U+{codepoint:04X} is not in smufl::ALL"));
                writeln!(svg, r#"<path d="{d}" transform="translate({x:.2},{y:.2}) scale({scale:.6})" fill="{color}"/>"#)
            }
            EngravingElement::Line { x1, y1, x2, y2, width } => writeln!(
                svg,
                r#"<line x1="{x1:.2}" y1="{y1:.2}" x2="{x2:.2}" y2="{y2:.2}" stroke="{color}" stroke-width="{width:.2}"/>"#,
            ),
            EngravingElement::Path { path } =>
                writeln!(svg, r#"<path d="{}" fill="{color}"/>"#, path_data(path, 2)),
            EngravingElement::Text { content, x, y, size } => writeln!(
                svg,
                r#"<text x="{x:.2}" y="{y:.2}" font-family="serif" font-size="{size:.1}" fill="{color}">{}</text>"#,
                escape_xml(content),
            ),
        }.expect("writing to a String");
    }
}

/// The `d` attribute of `path`, with `decimals` digits after the point.
pub(super) fn path_data(path: &BezPath, decimals: usize) -> String {
    let mut d = String::with_capacity(path.elements().len() * 16);
    for element in path.elements() {
        let (command, points): (char, &[kurbo::Point]) = match element {
            PathEl::MoveTo(a) => ('M', &[*a]),
            PathEl::LineTo(a) => ('L', &[*a]),
            PathEl::QuadTo(a, b) => ('Q', &[*a, *b]),
            PathEl::CurveTo(a, b, c) => ('C', &[*a, *b, *c]),
            PathEl::ClosePath => ('Z', &[]),
        };
        d.push(command);
        for (i, p) in points.iter().enumerate() {
            if i > 0 { d.push(' '); }
            write!(d, "{:.decimals$} {:.decimals$}", p.x, p.y).expect("writing to a String");
        }
    }
    d
}

fn escape_xml(s: &str) -> String {
    s.chars().fold(String::with_capacity(s.len()), |mut out, c| {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            // XML 1.0 has no spelling for these; one makes the document unreadable.
            c if c.is_control() && !matches!(c, '\t' | '\n' | '\r') => {}
            c => out.push(c),
        }
        out
    })
}
