#![cfg(test)]
use super::*;

#[test]
fn a_busy_preview_decoder_does_not_delay_an_upload() {
    let decoder = PreviewDecoder::default();
    let _busy = decoder.0.try_acquire_many(/*n*/ 2).unwrap();
    let mut png = std::io::Cursor::new(Vec::new());
    image::RgbImage::new(8, 8)
        .write_to(&mut png, ImageFormat::Png)
        .unwrap();
    assert!(decoder.decode_upload(png.get_ref(), "image.png").is_none());
}

#[test]
fn room_download_credentials_are_scoped_to_backend_content() {
    let base = "https://chatgpt.com/backend-api";
    assert!(matches!(
        download_location(base, "/backend-api/estuary/content?id=file"),
        Some(Download::Content(_))
    ));
    assert!(matches!(
        download_location(base, "https://files.oaiusercontent.com/item?sig=test"),
        Some(Download::Storage(_))
    ));
    let Some(Download::Content(url)) = download_location(
        base,
        "https://chatgpt-staging.com/__codex-api/estuary/decryption_proxy?token=a%2Fb",
    ) else {
        panic!("missing content")
    };
    assert_eq!(
        url.as_str(),
        "https://chatgpt.com/backend-api/estuary/decryption_proxy?token=a%2Fb"
    );
    let proxy = "https://chatgpt.com/backend-api/proxy";
    for link in [
        "/backend-api/proxy/estuary/content?id=file",
        "estuary/content?id=file",
    ] {
        let Some(Download::Content(url)) = download_location(proxy, link) else {
            panic!("configured backend prefix");
        };
        assert_eq!(
            url.as_str(),
            "https://chatgpt.com/backend-api/proxy/estuary/content?id=file"
        );
    }
    for link in [
        "//files.oaiusercontent.com/item",
        "https://example.org/backend-api/estuary/decryption_proxy?token=abc",
        "https://example.org/backend-api/estuary/content",
        "/backend-api/messaging/rooms/other",
        "http://files.oaiusercontent.com/item",
        "https://user@files.oaiusercontent.com/item",
        "https://files.oaiusercontent.com.example.org/item",
        "/backend-api/estuary/public_content/enc/a%2Fb",
    ] {
        assert!(download_location(base, link).is_none());
    }
}
