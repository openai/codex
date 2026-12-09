"""Pinned browser profile shared by live capture and offline verification."""

RENDERER_REVISION = "b20990f3e61cf8e8189b5db43677058144607a97"
HARNESS_REVISION = "f1c2e90dd57eb8685a7226e78031aa8fb0a4ab49"
CHROMIUM_VERSION = "156.0.8078.79"
FONT_VERSION = "16.0.04"
FONTS = {
    "unifont": "43212e71db37f8eaa2afb4cf786be778e4fcc010b86067950042778c0141d538",
    "unifont_upper": "248e27728297b4422b14f2bfb6baa6fb0218ad7ab19b8dfe88c8b303e0a41931",
}
FONT_SIZE = 16
LINE_HEIGHT = 20
CELL_WIDTH = 8


def profile():
    return {
        "renderer_revision": RENDERER_REVISION,
        "harness_revision": HARNESS_REVISION,
        "chromium": CHROMIUM_VERSION,
        "font": f"GNU Unifont {FONT_VERSION}",
        "font_sha256": FONTS,
    }


def grid():
    return {
        "cell_width_px": CELL_WIDTH,
        "line_height_px": LINE_HEIGHT,
        "font_size_px": FONT_SIZE,
    }
