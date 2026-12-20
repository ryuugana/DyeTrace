//! Finding every legend box the client draws, whatever the palette behind it.
//!
//! The client's legend box is an 8x8 black ring with a flat fill.  A palette can
//! have dark colours or dark contour bands right next to a box; those must not
//! hide it.  The run lengths and the "nothing dark above or below" test of the
//! old detector did hide real boxes on the colourful palette.

use dyetrace_core::image::{Image, Rgb};
use dyetrace_core::{markers, offsets, MAX_TARGETS};

const W: usize = 256;
const H: usize = 256;
const POINTER: (i32, i32) = (128, 128);
const OFFSETS: [(i32, i32); 5] = [(-47, -48), (29, -45), (0, 0), (-44, 23), (26, 30)];

fn frame() -> Image {
    let mut img = Image::filled(W, H, Rgb::new(0xB0, 0x70, 0x40));
    for y in 0..H as i32 {
        for x in 0..W as i32 {
            img.put_i(x, y, Rgb::new((x * 2) as u8, (y * 2) as u8, 0x90));
        }
    }
    img
}

fn legend_box(img: &mut Image, centre: (i32, i32), fill: Rgb) {
    let x0 = centre.0 - 4;
    let y0 = centre.1 - 4;
    for i in 0..8 {
        img.put_i(x0 + i, y0, Rgb::black());
        img.put_i(x0 + i, y0 + 7, Rgb::black());
        img.put_i(x0, y0 + i, Rgb::black());
        img.put_i(x0 + 7, y0 + i, Rgb::black());
    }
    for y in y0 + 1..y0 + 7 {
        for x in x0 + 1..x0 + 7 {
            img.put_i(x, y, fill);
        }
    }
}

/// Darken the rows just above and below a box, the way a contour band on a
/// colourful palette can.
fn dark_band_around(img: &mut Image, centre: (i32, i32)) {
    let x0 = centre.0 - 4;
    let y0 = centre.1 - 4;
    for y in [y0 - 2, y0 - 1, y0 + 8, y0 + 9] {
        for x in x0..x0 + 8 {
            img.put_i(x, y, Rgb::new(0x20, 0x20, 0x20));
        }
    }
}

fn expected_centres() -> Vec<(i32, i32)> {
    OFFSETS
        .iter()
        .map(|(dx, dy)| (POINTER.0 + dx + 10, POINTER.1 + dy))
        .collect()
}

#[test]
fn all_five_boxes_are_found_even_with_dark_bands_around_them() {
    let mut img = frame();
    let centres = expected_centres();
    let fills = [
        Rgb::new(0xB5, 0x69, 0x82),
        Rgb::new(0xE5, 0x56, 0x4F),
        Rgb::new(0x20, 0x90, 0x60),
        Rgb::new(0x9F, 0xB2, 0xDC),
        Rgb::new(0x72, 0x85, 0xB7),
    ];

    for (centre, fill) in centres.iter().zip(fills) {
        legend_box(&mut img, *centre, fill);
        dark_band_around(&mut img, *centre);
    }

    let mut found = markers::detect_boxes(&img, MAX_TARGETS);
    found.sort();
    let mut want = centres;
    want.sort();
    assert_eq!(found, want, "boxes found {found:?}, expected {want:?}");

    let table = offsets::from_boxes(&found, POINTER);
    assert_eq!(table.len(), 5, "table was {table:?}");
    for expected in OFFSETS {
        assert!(
            table.contains(&expected),
            "missing offset {expected:?} in {table:?}"
        );
    }
}

#[test]
fn a_box_with_a_black_fill_is_still_a_box() {
    let mut img = frame();
    let centre = (110, 120);
    legend_box(&mut img, centre, Rgb::black());

    assert_eq!(markers::detect_boxes(&img, MAX_TARGETS), vec![centre]);
}

#[test]
fn a_flat_dark_palette_has_no_boxes() {
    let img = Image::filled(W, H, Rgb::new(0x10, 0x10, 0x10));
    assert!(markers::detect_boxes(&img, MAX_TARGETS).is_empty());
}

#[test]
fn a_hollow_inside_a_larger_dark_structure_is_not_a_box() {
    let mut img = frame();
    // A larger dark panel with a light flat square ringed in black inside it.
    for y in 40..140 {
        for x in 40..140 {
            img.put_i(x, y, Rgb::new(0x10, 0x10, 0x10));
        }
    }
    legend_box(&mut img, (90, 90), Rgb::new(0xC0, 0xC0, 0xC0));

    assert!(markers::detect_boxes(&img, MAX_TARGETS).is_empty());
}
