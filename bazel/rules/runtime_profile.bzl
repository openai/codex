"""Rust settings for runtime package builds."""

RUNTIME_RUSTC_FLAGS = "@rules_rust//rust/settings:extra_rustc_flag"
_CGU = "@rules_rust//rust/settings:codegen_units"
_LTO = "@rules_rust//rust/settings:lto"

RUNTIME_RUST_SETTINGS = [RUNTIME_RUSTC_FLAGS, _CGU, _LTO]

# opt-level=3 disables assertions and overflow checks by default. When a
# package smoke test builds with opt-level=0, opt out explicitly.
_SMOKE_FLAGS = ["-Copt-level=0", "-Cdebug-assertions=no"]

def package_platform_rustc_flags():
    """Flags appended by the package transition for the selected target."""
    return select({
        "@platforms//os:macos": ["-Csplit-debuginfo=packed"],
        # Match the Cargo release linker for x86-64 static PIEs.
        "@llvm//platforms/config:linux_x86_64_musl": [
            "-Cllvm-args=--addrsig",
            "-Clink-arg=-Wl,--icf=safe,-z,pack-relative-relocs",
        ],
        "//conditions:default": [],
    })

def runtime_rust_settings(flags, smoke, platform_flags):
    """Return the Rust part of the package transition for target crates."""
    return {
        RUNTIME_RUSTC_FLAGS: flags + (_SMOKE_FLAGS if smoke else []) + platform_flags,
        _CGU: 256 if smoke else 4,
        _LTO: "off" if smoke else "thin",
    }
