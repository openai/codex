#![cfg(test)]

use super::SidebarImage;
use crate::pets::ImageProtocol;
use crate::pets::KittyPlacement;
use image::Rgb;
use image::RgbImage;
use image::codecs::jpeg::JpegEncoder;
use pretty_assertions::assert_eq;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

#[test]
fn sequential_jpeg_above_raster_limit_opens_at_sidebar_size() {
    // Alternating columns exercise AC decoding. Each block averages 64.
    let source = RgbImage::from_fn(6544, 1721, |x, _| {
        Rgb([if x.is_multiple_of(2) { 48 } else { 80 }; 3])
    });
    let mut bytes = Vec::new();
    JpegEncoder::new(&mut bytes).encode_image(&source).unwrap();
    drop(source);
    let preview = SidebarImage::decode(&bytes).unwrap();
    insta::assert_snapshot!(preview.label, @"JPG · 6544 × 1721");
    assert_eq!(preview.source_size, (6544, 1721));
    let expected = RgbImage::from_pixel(768, 202, Rgb([64; 3]));
    assert_eq!(preview.raster.into_rgb8(), expected);
}

#[test]
fn split_progressive_preview_requires_intact_scans_and_enough_memory() {
    // A 33×49 fixture with Cr, Y, Cb DC scans, AC scans, then a DC refinement.
    // Restarts every two MCUs. Its four solid regions align with 16×16 MCUs.
    let path =
        codex_utils_cargo_bin::find_resource!("tests/fixtures/progressive-squares.jpg").unwrap();
    let mut bytes = std::fs::read(path).unwrap();
    let decode = |input: &[u8], budget| {
        let mut limits = image::Limits::default();
        limits.max_alloc = Some(budget);
        crate::image_decode::scaled_jpeg(input, limits).map(|preview| (preview.image, preview.size))
    };
    let required = 3 * 4 * 6 * 2 + 5 * 7 * 3; // padded 4:2:0 DC blocks + RGB pixels
    assert!(decode(&bytes, required - 1).is_none());
    let top = [[79, 83, 208], [184, 53, 87]];
    let bottom = [[232, 160, 50], [49, 173, 89]];
    let expected = RgbImage::from_fn(7, 5, |x, y| {
        let [left, right] = if y < 2 { top } else { bottom };
        Rgb(if x < 3 { left } else { right })
    });
    assert_eq!(decode(&bytes, required), Some((expected.into(), (49, 33))));

    let rst0 = bytes.windows(2).position(|w| w == [0xff, 0xd0]).unwrap();
    assert!(decode(&bytes[..rst0 - 1], required).is_none());
    bytes[rst0 + 1] = 0xd1;
    assert!(decode(&bytes, required).is_none());
}

#[test]
fn sidebar_sends_pixels_directly_even_on_file_based_terminals() {
    let mut bytes = Vec::new();
    JpegEncoder::new(&mut bytes)
        .encode_image(&RgbImage::new(16, 16))
        .unwrap();
    let mut preview = SidebarImage::decode(&bytes).unwrap();
    let area = Rect::new(0, 0, 24, 8);
    for protocol in [ImageProtocol::KittyLocalFile, ImageProtocol::Kitty] {
        let placement = preview
            .paint(
                area,
                &mut Buffer::empty(area),
                Some(protocol),
                Some((8, 16)),
                |_, _| panic!("a supported protocol must render pixels"),
            )
            .unwrap();
        let mut output = Vec::new();
        let file = placement
            .image
            .draw(
                &mut output,
                placement.area,
                placement.first_row,
                KittyPlacement::Cursor(1),
            )
            .unwrap();
        assert!(file.is_none());
        let output = String::from_utf8(output).unwrap();
        assert!(output.contains("t=d,f=100"));
        assert!(output.contains("iVBORw0KGgo"));
    }
}
