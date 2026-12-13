$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$img = [System.Windows.Forms.Clipboard]::GetImage()
$source = $null
$png = $null
try {
    if ($null -eq $img) {
        # A redirected clipboard may supply PNG bytes even when Bitmap is unavailable.
        # Copy the native data while the clipboard is open, without deserializing objects.
        Add-Type -TypeDefinition @'
using System;
using System.IO;
using System.Runtime.InteropServices;

public static class ClipboardPng
{
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern uint RegisterClipboardFormat(string name);
    [DllImport("user32.dll")] static extern bool OpenClipboard(IntPtr owner);
    [DllImport("user32.dll")] static extern bool CloseClipboard();
    [DllImport("user32.dll")] static extern IntPtr GetClipboardData(uint format);
    [DllImport("kernel32.dll")] static extern UIntPtr GlobalSize(IntPtr handle);
    [DllImport("kernel32.dll")] static extern IntPtr GlobalLock(IntPtr handle);
    [DllImport("kernel32.dll")] static extern bool GlobalUnlock(IntPtr handle);

    public static MemoryStream Read(string name)
    {
        uint format = RegisterClipboardFormat(name);
        if (format == 0 || !OpenClipboard(IntPtr.Zero)) return null;
        try {
            IntPtr handle = GetClipboardData(format);
            if (handle == IntPtr.Zero) return null;
            IntPtr data = GlobalLock(handle);
            if (data == IntPtr.Zero) return null;
            try {
                return Copy(data, GlobalSize(handle).ToUInt64());
            } finally {
                GlobalUnlock(handle);
            }
        } finally {
            CloseClipboard();
        }
    }

    public static MemoryStream Copy(IntPtr data, ulong length)
    {
        if (length < 33 || length > 1024UL * 1024 * 1024) return null;
        byte[] bytes = new byte[(int)length];
        Marshal.Copy(data, bytes, 0, bytes.Length);
        // PNG signature, then the mandatory 13-byte IHDR chunk.
        if (BitConverter.ToString(bytes, 0, 16) != "89-50-4E-47-0D-0A-1A-0A-00-00-00-0D-49-48-44-52")
            return null;
        int width = System.Net.IPAddress.NetworkToHostOrder(BitConverter.ToInt32(bytes, 16));
        int height = System.Net.IPAddress.NetworkToHostOrder(BitConverter.ToInt32(bytes, 20));
        // Allow at most 512 MiB of pixels even for 16-bit RGBA.
        if (width <= 0 || height <= 0 || (long)width * height > 512L * 1024 * 1024 / 8)
            return null;
        return new MemoryStream(bytes, false);
    }
}
'@
        foreach ($format in 'image/png', 'PNG') {
            $source = [ClipboardPng]::Read($format)
            if ($null -eq $source) { continue }
            try {
                $img = [System.Drawing.Image]::FromStream($source, $false, $true)
                if ($img.RawFormat.Guid -eq [System.Drawing.Imaging.ImageFormat]::Png.Guid) { break }
            } catch {
                # A valid header can precede a truncated image. Try the other format.
            }
            if ($null -ne $img) { $img.Dispose(); $img = $null }
            $source.Dispose()
            $source = $null
        }
        if ($null -eq $img) { exit 1 }
    }
    $png = [System.IO.MemoryStream]::new()
    $img.Save($png, [System.Drawing.Imaging.ImageFormat]::Png)
    if ($png.Length -gt 1GB) { exit 1 }
    $png.WriteTo([Console]::OpenStandardOutput())
} finally {
    if ($null -ne $png) { $png.Dispose() }
    if ($null -ne $img) { $img.Dispose() }
    if ($null -ne $source) { $source.Dispose() }
}
