//! Detecting the client's legend boxes.
//!
//! Each dye slot draws a crosshair (the sample point) joined by a short neck to
//! a box that displays the colour found there.  The box is a dark ring with a
//! flat interior.  Boxes are detected rather than crosshairs because the ring
//! is unambiguous against a random gradient.
//!
//! The ring is looked for as a fixed 7-10 px square rather than as the end of a
//! run of dark pixels: a palette with dark colours or dark contour bands can
//! continue the dark run past the ring, which used to hide a real box by making
//! it look wider than it is.  A box surrounded on all sides by a larger dark
//! structure is still rejected.

use crate::image::{Image, Rgb};
use crate::MAX_TARGETS;

/// Ring colour: the outline is drawn in black.
fn ring(px: Rgb) -> bool {
    px.r < 70 && px.g < 70 && px.b < 70
}

/// Is the pixel at a signed position in the image, and part of a dark ring?
/// Out of bounds is neither dark nor a valid ring pixel.
fn dark_at(img: &Image, x: i32, y: i32) -> Option<bool> {
    if x < 0 || y < 0 || x >= img.width() as i32 || y >= img.height() as i32 {
        return None;
    }
    Some(ring(img.at(x, y)))
}

fn is_dark(img: &Image, x: i32, y: i32) -> bool {
    dark_at(img, x, y).unwrap_or(false)
}

/// Is the interior of the candidate box a single flat colour?
///
/// The whole interior inside the 1 px ring is checked, edge included: a
/// candidate that swallowed the row of a neighbouring dark band as extra
/// border would then have that row inside its interior and be rejected.
fn interior_is_flat(img: &Image, x: i32, y: i32, len: i32, hgt: i32) -> bool {
    let reference = img.at(x + 1, y + 1);
    let mut jy = y + 1;
    while jy <= y + hgt - 2 {
        let mut jx = x + 1;
        while jx <= x + len - 2 {
            let p = img.at(jx, jy);
            if (p.r as i32 - reference.r as i32).abs() > 8
                || (p.g as i32 - reference.g as i32).abs() > 8
                || (p.b as i32 - reference.b as i32).abs() > 8
            {
                return false;
            }
            jx += 1;
        }
        jy += 1;
    }
    true
}

/// Are all pixels just outside one side of the square dark?
fn side_outside_dark(img: &Image, points: impl Iterator<Item = (i32, i32)>) -> bool {
    let mut any = false;
    for (x, y) in points {
        match dark_at(img, x, y) {
            Some(true) => any = true,
            _ => return false,
        }
    }
    any
}

/// Is this candidate a square of dark pixels with a flat interior?
///
/// At most one pixel of the outline may be off, as the renderer can anti-alias
/// a corner.  The box is rejected when it blends into a larger dark structure:
/// either the same dark colour surrounds all four sides, or the interior is
/// dark too and the square sits inside a dark run on at least one side.
fn candidate(img: &Image, x: i32, y: i32, len: i32, hgt: i32) -> Option<(i32, i32)> {
    if x + len > img.width() as i32 || y + hgt > img.height() as i32 {
        return None;
    }

    let mut missing = 0;
    for i in 0..len {
        if !is_dark(img, x + i, y) {
            missing += 1;
        }
        if !is_dark(img, x + i, y + hgt - 1) {
            missing += 1;
        }
    }
    for j in 0..hgt {
        if !is_dark(img, x, y + j) {
            missing += 1;
        }
        if !is_dark(img, x + len - 1, y + j) {
            missing += 1;
        }
    }
    if missing > 2 {
        return None;
    }

    let top = side_outside_dark(img, (0..len).map(|i| (x + i, y - 1)));
    let bottom = side_outside_dark(img, (0..len).map(|i| (x + i, y + hgt)));
    let left = side_outside_dark(img, (0..hgt).map(|j| (x - 1, y + j)));
    let right = side_outside_dark(img, (0..hgt).map(|j| (x + len, y + j)));
    let dark_sides = [top, bottom, left, right]
        .into_iter()
        .filter(|side| *side)
        .count();
    if dark_sides == 4 {
        return None;
    }
    if is_dark(img, x + 1, y + 1) && dark_sides >= 1 {
        return None;
    }

    if !interior_is_flat(img, x, y, len, hgt) {
        return None;
    }

    Some((x + len / 2, y + hgt / 2))
}

/// Centres of the legend boxes, in raster order, at most `max` of them.
pub fn detect_boxes(img: &Image, max: usize) -> Vec<(i32, i32)> {
    let w = img.width() as i32;
    let h = img.height() as i32;
    let mut found: Vec<(i32, i32)> = Vec::with_capacity(MAX_TARGETS);

    'rows: for y in 0..h - 6 {
        for x in 0..w - 6 {
            if found.len() >= max {
                break 'rows;
            }
            if !is_dark(img, x, y) {
                continue;
            }

            // Try the measured 8 px box first, then the sizes the old run
            // detector accepted.  A real 8 px box must not be mistaken for a
            // 7 px one when its interior happens to be dark.
            let mut matched = false;
            'sizes: for len in [8, 7, 9, 10] {
                if x + len > w {
                    continue;
                }
                for hgt in [8, 7, 9, 10] {
                    if y + hgt > h {
                        continue;
                    }
                    let Some(centre) = candidate(img, x, y, len, hgt) else {
                        continue;
                    };
                    let duplicate = found
                        .iter()
                        .any(|c| (c.0 - centre.0).abs() <= 3 && (c.1 - centre.1).abs() <= 3);
                    if !duplicate {
                        found.push(centre);
                    }
                    matched = true;
                    break 'sizes;
                }
            }
            if matched && found.len() >= max {
                break 'rows;
            }
        }
    }

    found
}

/// Colour displayed by a box, i.e. the colour sampled at its crosshair.
pub fn box_fill(img: &Image, centre: (i32, i32)) -> Rgb {
    img.at(centre.0, centre.1)
}

/// The sample point a box stands for.
pub fn sample_point(centre: (i32, i32)) -> (i32, i32) {
    (centre.0 + crate::CROSSHAIR_DX, centre.1)
}
