#![cfg(test)]

use super::clipboard_images;
use image::DynamicImage;
use pretty_assertions::assert_eq;

#[test]
fn clipboard_images_prefer_all_decodable_files_in_clipboard_order() {
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("b.png");
    let second = dir.path().join("a.png");
    let invalid = dir.path().join("invalid.png");
    let portrait = DynamicImage::new_rgba8(/*width*/ 1, /*height*/ 2);
    let landscape = DynamicImage::new_rgba8(/*width*/ 2, /*height*/ 1);
    portrait.save(&first).unwrap();
    landscape.save(&second).unwrap();
    std::fs::write(&invalid, b"invalid").unwrap();

    let images = clipboard_images(vec![first, invalid.clone(), second], || {
        panic!("a clipboard preview must not duplicate a copied file")
    })
    .unwrap();
    assert_eq!(images.collect::<Vec<_>>(), vec![portrait, landscape]);

    let preview = DynamicImage::new_rgba8(/*width*/ 1, /*height*/ 1);
    let images = clipboard_images(vec![invalid], || Ok(preview.clone())).unwrap();
    assert_eq!(images.collect::<Vec<_>>(), vec![preview]);
}
