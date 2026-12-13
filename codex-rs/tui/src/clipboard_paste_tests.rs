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

#[cfg(windows)]
#[test]
fn wsl_helper_handles_bitmap_and_raw_png_without_accessing_the_clipboard() {
    use super::WSL_IMAGE_SCRIPT;

    let helper = WSL_IMAGE_SCRIPT
        .replace("[System.Windows.Forms.Clipboard]::GetImage()", "$bitmap")
        .replace("[ClipboardPng]::Read(", "Read-SyntheticPng (");
    assert!(!helper.contains("System.Windows.Forms.Clipboard"));
    assert!(!helper.contains("[ClipboardPng]::Read"));
    for (case, exit_code) in [
        ("bitmap", 0),
        ("image/png", 0),
        ("PNG", 0),
        ("corrupt", 1),
        ("corrupt-then-PNG", 0),
        ("oversized", 1),
        ("text", 1),
    ] {
        let script = format!(
            r#"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
$image = [System.Drawing.Bitmap]::new(12, 7)
$image.SetPixel(1, 1, [System.Drawing.Color]::Red)
$bitmap = $null
if ('{case}' -eq 'bitmap') {{ $bitmap = $image }}
function Read-SyntheticPng($format) {{
    if ('{case}' -eq 'bitmap') {{ throw 'Unexpected fallback' }}
    $available = switch ('{case}') {{
        'text' {{ return $null }}
        'PNG' {{ 'PNG' }}
        'corrupt-then-PNG' {{ 'image/png', 'PNG' }}
        default {{ 'image/png' }}
    }}
    if ($format -notin $available) {{ return $null }}
    $stream = [System.IO.MemoryStream]::new()
    $image.Save($stream, [System.Drawing.Imaging.ImageFormat]::Png)
    if ($format -eq 'image/png' -and '{case}' -like 'corrupt*') {{ $stream.SetLength(35) }}
    $bytes = $stream.ToArray()
    $stream.Dispose()
    if ('{case}' -eq 'oversized') {{
        # Declare 8193 x 8192 pixels without allocating an oversized bitmap.
        [byte[]]$dimensions = 0, 0, 32, 1, 0, 0, 32, 0
        $dimensions.CopyTo($bytes, 16)
    }}
    $buffer = [System.Runtime.InteropServices.GCHandle]::Alloc($bytes, 'Pinned')
    try {{
        $source = [ClipboardPng]::Copy($buffer.AddrOfPinnedObject(), $bytes.Length)
        if ('{case}' -eq 'oversized' -and $null -ne $source) {{ exit 2 }}
        return $source
    }} finally {{
        $buffer.Free()
    }}
}}
{helper}
"#
        );
        let output = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-Command", &script])
            .output()
            .expect("Windows PowerShell");
        assert_eq!(
            output.status.code(),
            Some(exit_code),
            "{case}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        if exit_code == 0 {
            let image =
                image::load_from_memory_with_format(&output.stdout, image::ImageFormat::Png)
                    .unwrap()
                    .to_rgba8();
            assert_eq!(image.dimensions(), (12, 7));
            assert_eq!(image.get_pixel(1, 1).0, [255, 0, 0, 255]);
            assert_eq!(image.get_pixel(0, 0).0[3], 0);
        } else {
            assert!(output.stdout.is_empty(), "{case}");
        }
    }
}
