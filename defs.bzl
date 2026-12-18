load("@crates//:data.bzl", "DEP_DATA")
load("@crates//:defs.bzl", "all_crate_deps")
load("@rules_python//python:py_runtime_info.bzl", "PyRuntimeInfo")
load("@rules_rust//cargo/private:cargo_build_script_wrapper.bzl", "cargo_build_script")
load("@rules_rust//rust:defs.bzl", "rust_binary", "rust_library", "rust_proc_macro", "rust_test")
load("//bazel/rules/testing:foreign_platform_binary.bzl", "foreign_platform_binary")
load("//bazel/rules/testing/wine:wine_runtime.bzl", "WINE_TEST_TARGET_COMPATIBLE_WITH", "wine_test_runtime")

# Reserve 8 MiB of stack on Windows and statically link the CRT on MSVC.
# V8's x64 allocator shim defines malloc/free; importing them from dynamic UCRT
# as well replaces the import thunks during linking.
WINDOWS_GNULLVM_RUSTC_LINK_FLAGS = [
    "-C",
    "link-arg=-Wl,--stack,8388608",  # 8 MiB
]

WINDOWS_RUSTC_LINK_FLAGS = select({
    "@llvm//constraints/windows/abi:gnullvm": WINDOWS_GNULLVM_RUSTC_LINK_FLAGS,
    "@llvm//constraints/windows/abi:msvc": [
        "-C",
        "link-arg=/STACK:8388608",  # 8 MiB
        "-C",
        "target-feature=+crt-static",
    ],
    "//conditions:default": [],
})

WINDOWS_GNULLVM_INCOMPATIBLE = select({
    "@llvm//constraints/windows/abi:gnullvm": ["@platforms//:incompatible"],
    "//conditions:default": [],
})

WINDOWS_GNULLVM_ONLY = select({
    "@llvm//constraints/windows/abi:gnullvm": [],
    "//conditions:default": ["@platforms//:incompatible"],
})

# libwebrtc uses Objective-C categories from native archives. Any Bazel-linked
# macOS binary/test that can pull it in must keep category symbols alive.
MACOS_WEBRTC_RUSTC_LINK_FLAGS = select({
    "@platforms//os:macos": [
        "-C",
        "link-arg=-ObjC",
        "-C",
        "link-arg=-lc++",
    ],
    "//conditions:default": [],
})

# The app-server login_port lock is process-local. Route every case taking
# it to the same shard so a sibling cannot cancel the active login on 1455.
# Change only the hash input, never the libtest names or filters.
_LOGIN_CASES = [
    "browser_login_bootstraps_through_system_proxy",
    "login_account_chatgpt_includes_forced_workspace_allowlist_query_param",
    "login_account_chatgpt_includes_forced_workspace_query_param",
    "login_account_chatgpt_redirects_to_hosted_success_page",
    "login_account_chatgpt_start_can_be_cancelled",
    "login_account_chatgpt_uses_oauth_overrides",
    "saved_logins_sharing_a_workspace_remain_distinct",
    "set_auth_token_cancels_active_chatgpt_login",
    "sso_sign_in_and_cancel",
]
_LOGIN_PATTERN = "^(.*::)?(" + "|".join(_LOGIN_CASES) + ")$"
_LOGIN_KEY = "suite::v2::account::login_account_chatgpt_uses_oauth_overrides"
_LOGIN_SHARD_KEY = '        if (name ~ /%s/) name = "%s"\n' % (_LOGIN_PATTERN, _LOGIN_KEY)
_WINDOWS_LOGIN_KEY = "($test -creplace '%s', '%s')" % (_LOGIN_PATTERN, _LOGIN_KEY)

# Small suites retain their existing launcher bytes and cached results.
# Large suites hash all names at once instead of forking a shell per case.
# Both paths share the same partition validation, skip filters and execution.
_BATCH_SHARD_FILTER = r"""  if [[ "${has_shards}" == "1" ]]; then
    # Hash after validating the partition and before the existing skip filters.
    test_list="$(LC_ALL=C awk -v total="${TOTAL_SHARDS}" -v shard="${SHARD_INDEX}" '
      BEGIN {
        if (total !~ /^[1-9][0-9]*$/ || shard !~ /^(0|[1-9][0-9]*)$/ || shard + 0 >= total + 0) {
          print "Invalid libtest shard index or count" > "/dev/stderr"
          exit 1
        }
        # Portable awk has no bitwise operations. Tabulate XOR of
        # nibbles, building each entry from the shorter bit strings.
        for (x = 0; x < 16; x++)
          for (y = 0; y < 16; y++)
            xors[x * 16 + y] = 2 * xors[int(x / 2) * 16 + int(y / 2)] + (x + y) % 2
        for (x = 1; x < 256; x++) ord[sprintf("%c", x)] = x
      }
      function shard_index(name,    hash, i, byte, low, mixed) {
__SHARD_KEY__        hash = 2166136261
        for (i = 1; i <= length(name); i++) {
          byte = ord[substr(name, i, 1)]
          low = hash % 256
          mixed = 16 * xors[int(low / 16) * 16 + int(byte / 16)] + xors[(low % 16) * 16 + byte % 16]
          # FNV-1a: multiply by 2^24 + 403 modulo 2^32. Only
          # the low byte contributes to the shifted term. Splitting
          # the product keeps it exact in double precision.
          hash = ((hash - low + mixed) * 403 + mixed * 16777216) % 4294967296
        }
        return hash % total
      }
      length($0) && shard_index($0) == shard { print }
    ' <<< "${test_list}")"
    has_shards=0
  fi

"""

def _workspace_root_test_impl(ctx):
    is_windows = ctx.target_platform_has_constraint(ctx.attr._windows_constraint[platform_common.ConstraintValueInfo])
    launcher = ctx.actions.declare_file(ctx.label.name + ".bat" if is_windows else ctx.label.name)
    test_bin = ctx.executable.test_bin
    workspace_root_marker = ctx.file.workspace_root_marker
    launcher_template = ctx.file._windows_launcher_template if is_windows else ctx.file._bash_launcher_template
    runfile_env_exports = _windows_runfile_env_exports(ctx) if is_windows else _bash_runfile_env_exports(ctx)
    workspace_root_setup = _windows_workspace_root_setup(ctx) if is_windows else _bash_workspace_root_setup(ctx)

    # Suites that launch the stamped CLI already get a new key each revision.
    # Keep the launcher byte-identical for suites that can reuse cached results.
    login_suite = ctx.label.package == "codex-rs/app-server" and ctx.label.name in [
        "app-server-all-test",
        "app-server-all-wine-exec-test",
        "app-server-all-test-windows-cross",
    ]
    batch = not is_windows and (login_suite or (ctx.attr.shard_count >= 8 and "CARGO_BIN_EXE_codex" in ctx.attr.runfile_env.values()))
    shard_key = _LOGIN_SHARD_KEY if login_suite else ""
    ctx.actions.expand_template(
        template = launcher_template,
        output = launcher,
        is_executable = True,
        substitutions = {
            "__RUNFILE_ENV_EXPORTS__": runfile_env_exports,
            "__TEST_BIN__": test_bin.short_path,
            "__WINDOWS_SHARD_KEY__": _WINDOWS_LOGIN_KEY if login_suite else "$test",
            "__LIST_FILTER__": "sed -n 's/: test$//p' | LC_ALL=C sort" if batch else "grep ': test$' | sed 's/: test$//' | LC_ALL=C sort || true",
            "__BATCH_SHARD_FILTER__": _BATCH_SHARD_FILTER.replace("__SHARD_KEY__", shard_key) if batch else "",
            "__WORKSPACE_ROOT_SETUP__": workspace_root_setup,
            "__WORKSPACE_ROOT_MARKER__": workspace_root_marker.short_path,
        },
    )

    runfiles = ctx.runfiles(files = [test_bin, workspace_root_marker]).merge(ctx.attr.test_bin[DefaultInfo].default_runfiles)
    if ctx.attr.python_runtime:
        python = ctx.attr.python_runtime[PyRuntimeInfo]
        runfiles = runfiles.merge(ctx.runfiles(files = [python.interpreter], transitive_files = python.files))
    for data_dep in ctx.attr.data:
        runfiles = runfiles.merge(ctx.runfiles(files = data_dep[DefaultInfo].files.to_list()))
        runfiles = runfiles.merge(data_dep[DefaultInfo].default_runfiles)
    for runfile_dep in ctx.attr.runfile_env:
        runfile = _runfile_env_file(runfile_dep)
        runfiles = runfiles.merge(ctx.runfiles(files = [runfile]))
        runfiles = runfiles.merge(runfile_dep[DefaultInfo].default_runfiles)

    if ctx.file.windows_runtime:
        runfiles = runfiles.merge(ctx.runfiles(files = [ctx.file.windows_runtime]))

    location_targets = {}
    for target in (
        ctx.attr.data +
        [ctx.attr.test_bin, ctx.attr.workspace_root_marker] +
        ctx.attr.runfile_env.keys()
    ):
        location_targets[target.label] = target
    env = {
        key: ctx.expand_location(value, targets = location_targets.values())
        for key, value in ctx.attr.env.items()
    }
    if ctx.attr.test_threads:
        env["RUST_TEST_THREADS"] = str(ctx.attr.test_threads)

    # Keep Windows PR exclusions out of unrelated test action cache keys.
    inherited_env = ctx.attr.env_inherit
    if is_windows and ctx.label.name in ("core-all-test", "tui-unit-tests"):
        inherited_env = inherited_env + ["CODEX_BAZEL_TEST_SKIP_FILTERS"]

    return [
        DefaultInfo(
            executable = launcher,
            files = depset([launcher]),
            runfiles = runfiles,
        ),
        RunEnvironmentInfo(
            environment = env,
            inherited_environment = inherited_env,
        ),
    ]

def _bash_runfile_env_exports(ctx):
    lines = []
    if ctx.attr.python_runtime:
        interpreter = ctx.attr.python_runtime[PyRuntimeInfo].interpreter
        lines.extend([
            'python="$(resolve_runfile "{}")"'.format(_runfile_logical_path(interpreter)),
            'export PATH="${python%/*}:$PATH"',
        ])
    for runfile_dep, env_var in ctx.attr.runfile_env.items():
        runfile = _runfile_env_file(runfile_dep)
        lines.append('RUNFILE_ENV_ARGS+=("{}=$(resolve_runfile "{}")")'.format(env_var, _runfile_logical_path(runfile)))
    return "\n".join(lines)

def _windows_runfile_env_exports(ctx):
    lines = []
    for runfile_dep, env_var in ctx.attr.runfile_env.items():
        runfile = _runfile_env_file(runfile_dep)
        lines.append('call :resolve_runfile "{}"'.format(_runfile_logical_path(runfile)))
        lines.append("if errorlevel 1 exit /b 1")
        lines.append('set "{}=!resolve_runfile_result!"'.format(env_var))
    if ctx.file.windows_runtime:
        lines.extend([
            'call :resolve_runfile "{}"'.format(_runfile_logical_path(ctx.file.windows_runtime)),
            "if errorlevel 1 exit /b 1",
            'set "PATH=!resolve_runfile_result!\\bin;!PATH!"',
        ])
    return "\n".join(lines)

def _runfile_env_file(target):
    executable = target[DefaultInfo].files_to_run.executable
    if executable != None:
        return executable

    files = target[DefaultInfo].files.to_list()
    if len(files) != 1:
        fail("{} must provide an executable or exactly one file for runfile_env".format(target.label))
    return files[0]

def _runfile_logical_path(file):
    return file.short_path.removeprefix("../")

def _bash_workspace_root_setup(ctx):
    setup = 'export INSTA_WORKSPACE_ROOT="${workspace_root}"'
    if ctx.attr.chdir_workspace_root:
        setup += '\ncd "${workspace_root}"'

    # Only the dedicated macOS launchers split each original bucket.
    # Leave Linux and other suites' generated launcher bytes unchanged.
    if ctx.label.name in ("core-all-test", "app-server-all-test") and ctx.target_platform_has_constraint(ctx.attr._macos_constraint[platform_common.ConstraintValueInfo]):
        setup += r"""
if [[ -n "${CODEX_MACOS_TEST_PART+x}" ]]; then
  [[ "${CODEX_MACOS_TEST_PART}" =~ ^([12])/2$ ]] || exit 1
  part=${BASH_REMATCH[1]}
  [[ ${TEST_TOTAL_SHARDS:-} == 16 ]] || exit 1
  [[ ${TEST_SHARD_INDEX:-} =~ ^([0-9]|1[0-5])$ ]] || exit 1
  # Both halves map back to the original bucket modulo 16.
  RULES_RUST_TEST_SHARD_INDEX=$((TEST_SHARD_INDEX + (part - 1) * 16))
  RULES_RUST_TEST_TOTAL_SHARDS=32
  unset CODEX_MACOS_TEST_PART
fi
"""
    return setup

def _windows_workspace_root_setup(ctx):
    setup = 'set "INSTA_WORKSPACE_ROOT=%workspace_root%"'
    if ctx.attr.chdir_workspace_root:
        setup += '\ncd /d "%workspace_root%" || exit /b 1'

    # Windows CI spreads each large suite over several workers. Restore
    # the original 16 libtest IDs before listing, filtering and batching.
    if ctx.label.name in ("core-all-test", "app-server-all-test"):
        workers = 4 if ctx.label.name == "app-server-all-test" else 2
        setup += """
if defined CODEX_WINDOWS_SUITE_GROUP (
  if not "{count}"=="16" exit /b 1
  if not "!TEST_TOTAL_SHARDS!"=="{partitions}" exit /b 1
  set "valid_shard_index="
  for /L %%i in (0,1,{last}) do if "!TEST_SHARD_INDEX!"=="%%i" set "valid_shard_index=1"
  if not defined valid_shard_index exit /b 1
  set "valid_shard_index="
  if defined RULES_RUST_TEST_SHARD_INDEX exit /b 1
  if defined RULES_RUST_TEST_TOTAL_SHARDS exit /b 1
  if not "!CODEX_WINDOWS_SUITE_GROUP!"=="0" if not "!CODEX_WINDOWS_SUITE_GROUP!"=="1" if not "!CODEX_WINDOWS_SUITE_GROUP!"=="2" if not "!CODEX_WINDOWS_SUITE_GROUP!"=="3" exit /b 1
  if !CODEX_WINDOWS_SUITE_GROUP! GEQ {workers} exit /b 1
  set /a "TEST_SHARD_INDEX={workers}*TEST_SHARD_INDEX+CODEX_WINDOWS_SUITE_GROUP"
  set "TEST_TOTAL_SHARDS=16"
  set "CODEX_WINDOWS_SUITE_GROUP="
)
""".format(count = ctx.attr.shard_count, partitions = 16 // workers, last = 16 // workers - 1, workers = workers)
    return setup

workspace_root_test = rule(
    implementation = _workspace_root_test_impl,
    test = True,
    toolchains = ["@bazel_tools//tools/test:default_test_toolchain_type"],
    attrs = {
        "chdir_workspace_root": attr.bool(
            default = True,
        ),
        "data": attr.label_list(
            allow_files = True,
        ),
        "env": attr.string_dict(),
        "env_inherit": attr.string_list(),
        "python_runtime": attr.label(cfg = "exec", providers = [PyRuntimeInfo]),
        "runfile_env": attr.label_keyed_string_dict(
            allow_files = True,
            cfg = "target",
        ),
        "test_bin": attr.label(
            cfg = "target",
            executable = True,
            mandatory = True,
        ),
        "test_threads": attr.int(),
        "windows_runtime": attr.label(allow_single_file = True),
        "workspace_root_marker": attr.label(
            allow_single_file = True,
            mandatory = True,
        ),
        "_macos_constraint": attr.label(
            default = "@platforms//os:macos",
            providers = [platform_common.ConstraintValueInfo],
        ),
        "_windows_constraint": attr.label(
            default = "@platforms//os:windows",
            providers = [platform_common.ConstraintValueInfo],
        ),
        "_bash_launcher_template": attr.label(
            allow_single_file = True,
            default = "//:workspace_root_test_launcher.sh.tpl",
        ),
        "_windows_launcher_template": attr.label(
            allow_single_file = True,
            default = "//:workspace_root_test_launcher.bat.tpl",
        ),
    },
)

def codex_rust_crate(
        name,
        crate_name,
        crate_features = [],
        crate_srcs = None,
        unit_test_srcs = [],
        crate_edition = None,
        proc_macro = False,
        build_script_enabled = True,
        build_script_data = [],
        compile_data = [],
        binary_compile_data_extra = {},
        test_only_binaries = [],
        lib_data_extra = [],
        rustc_flags_extra = [],
        binary_rustc_flags_extra = {},
        binaries_with_build_commit = [],
        rustc_env = {},
        rustc_env_files = [],
        deps_extra = [],
        integration_compile_data_extra = [],
        integration_test_args = [],
        unit_test_args = [],
        unit_test_env = {},
        binary_test_target_compatible_with = [],
        binary_unit_test_windows_runtime = None,
        integration_test_timeout = None,
        test_data_extra = [],
        linux_python_tests = [],
        test_shard_counts = {},
        test_tags = [],
        test_threads = 0,
        unit_test_timeout = None,
        extra_binaries = [],
        extra_binaries_non_windows = [],
        run_tests_with_wine_exec = False,
        integration_test_tags = {},
        local_linux_cases = {},
        exclusive_linux_cases = {}):
    """Defines a Rust crate with library, binaries, and tests wired for Bazel + Cargo parity.

    The macro mirrors Cargo conventions: it builds a library when `src/` exists,
    wires build scripts, exports `CARGO_BIN_EXE_*` for integration tests, and
    creates unit + integration test targets. Dependency buckets map to the
    Cargo.lock resolution in `@crates`.

    Args:
        name: Bazel target name for the library, should be the directory name.
            Example: `app-server`.
        crate_name: Cargo crate name from Cargo.toml
            Example: `codex_app_server`.
        crate_features: Cargo features to enable for this crate.
            Crates are only compiled in a single configuration across the workspace, i.e.
            with all features in this list enabled. So use sparingly, and prefer to refactor
            optional functionality to a separate crate.
        crate_srcs: Optional explicit library srcs; [] disables the library target.
            Defaults to `src/**/*.rs` excluding binary entrypoints.
        unit_test_srcs: Rust modules loaded only under cfg(test). Excluded from
            library and binary sources, but available when compiling unit tests.
        crate_edition: Rust edition override, if not default.
            You probably don't want this, it's only here for a single caller.
        proc_macro: Whether this crate builds a proc-macro library.
        build_script_data: Data files exposed to the build script at runtime.
        compile_data: Non-Rust compile-time data for the library target.
        binary_compile_data_extra: Mapping from binary names to extra non-Rust
            compile-time data for those binary targets.
        test_only_binaries: Binary names used only as test fixtures.
        lib_data_extra: Extra runtime data for the library target.
        binary_rustc_flags_extra: Mapping from binary names to extra rustc
            flags for those binary targets.
        binaries_with_build_commit: Binary names that embed STABLE_GIT_COMMIT from the
            generated build-commit environment file. Other workspace status is
            excluded from their compilation inputs.
        rustc_env: Extra rustc_env entries to merge with defaults.
        rustc_env_files: Generated compiler environment files for the library target.
        deps_extra: Extra normal deps beyond @crates resolution.
            Typically only needed when features add additional deps.
        integration_compile_data_extra: Additional compile-time inputs for integration
            tests, including resources embedded with include_str! or include_bytes!.
        integration_test_args: Optional args for integration test binaries.
        unit_test_args: Optional args for the unit test binary.
        unit_test_env: Extra runtime environment entries for library unit tests.
        binary_test_target_compatible_with: Platform constraints for binary unit tests.
        binary_unit_test_windows_runtime: Runtime directory containing bin/ DLLs for Windows binary unit tests.
        integration_test_timeout: Optional Bazel timeout for integration test
            targets generated from `tests/*.rs`.
        test_data_extra: Extra runtime data for tests.
        test_shard_counts: Mapping from generated test target name to Bazel
            shard count. Matching tests use native Bazel sharding on the outer
            workspace-root launcher, not rules_rust's inner sharding wrapper.
            The launcher resolves the real Rust test binary through runfiles
            and then assigns each libtest case to a stable bucket by hashing
            the test name. Matching tests are also marked flaky, which gives
            them Bazel's default three attempts.
        linux_python_tests: Unit and integration test names that run python3 on Linux.
        local_linux_cases: Exact libtest names keyed by test launcher. On Linux,
            run these cases in a companion launcher with no-remote-exec.
        exclusive_linux_cases: Exact libtest names keyed by native integration
            test launcher. On Linux, run these cases serially in one launcher.
            When running locally, wait for other Bazel builds and tests first.
        test_tags: Tags applied to unit + integration test targets.
            Typically used to disable the sandbox, but see https://bazel.build/reference/be/common-definitions#common.tags
        integration_test_tags: Extra execution tags keyed by native integration
            test name. Compilation, Wine and Windows cross tests are unaffected.
        test_threads: Optional Rust test thread limit for sharded integration tests.
        unit_test_timeout: Optional Bazel timeout for the unit-test target
            generated from `src/**/*.rs`.
        extra_binaries: Additional binary labels to surface as test data and
            `CARGO_BIN_EXE_*` environment variables. These are only needed for binaries from a different crate.
        extra_binaries_non_windows: Like `extra_binaries`, but omitted from
            Windows test data and environment variables. Tests using these
            binaries must be excluded when targeting Windows.
        run_tests_with_wine_exec: Boolean, defaults to False. Whether to emit a
            Wine-exec variant for each integration test. Variants inherit the
            native test's timeout, tags, and shard count.
    """
    test_env = {
        # The launcher resolves an absolute workspace root at runtime so
        # manifest-only platforms like macOS still point Insta at the real
        # `codex-rs` checkout.
        "INSTA_WORKSPACE_ROOT": ".",
        "INSTA_SNAPSHOT_PATH": "src",
    }

    native.filegroup(
        name = "package-files",
        srcs = native.glob(
            ["**"],
            exclude = [
                "**/BUILD.bazel",
                "BUILD.bazel",
                "target/**",
            ],
            allow_empty = True,
        ),
        visibility = ["//visibility:public"],
    )

    package_data = DEP_DATA.get(native.package_name())
    rustc_env = {
        "BAZEL_PACKAGE": native.package_name(),
        "CARGO_PKG_NAME": package_data["package_name"],
    } | rustc_env

    # Insta also reads this during macro expansion. Match the test launcher's
    # workspace-relative root instead of embedding CARGO_MANIFEST_DIR.
    test_rustc_env = rustc_env | {"INSTA_WORKSPACE_ROOT": "."}

    manifest_relpath = native.package_name()
    if manifest_relpath.startswith("codex-rs/"):
        manifest_relpath = manifest_relpath[len("codex-rs/"):]
    manifest_path = manifest_relpath + "/Cargo.toml"

    crate_version = package_data["version"]
    binaries = package_data["binaries"]

    lib_srcs = crate_srcs if crate_srcs != None else native.glob(["src/**/*.rs"], exclude = binaries.values(), allow_empty = True)
    lib_srcs = [src for src in lib_srcs if src not in unit_test_srcs]

    maybe_deps = []

    if build_script_enabled and native.glob(["build.rs"], allow_empty = True):
        cargo_build_script(
            name = name + "-build-script",
            pkg_name = package_data["package_name"],
            srcs = ["build.rs"],
            deps = all_crate_deps(build = True),
            data = build_script_data,
            version = crate_version,
        )

        maybe_deps += [name + "-build-script"]

    if lib_srcs:
        lib_rule = rust_proc_macro if proc_macro else rust_library
        lib_rule(
            name = name,
            crate_name = crate_name,
            crate_features = crate_features,
            deps = all_crate_deps() + maybe_deps + deps_extra,
            compile_data = compile_data,
            data = lib_data_extra,
            srcs = lib_srcs,
            edition = crate_edition,
            rustc_flags = rustc_flags_extra,
            rustc_env = rustc_env,
            rustc_env_files = rustc_env_files,
            version = crate_version,
            visibility = ["//visibility:public"],
        )

        unit_test_name = name + "-unit-tests"
        unit_test_binary = name + "-unit-tests-bin"
        unit_test_shard_count = _test_shard_count(test_shard_counts, unit_test_name)

        # Shard at the workspace_root_test layer. rules_rust's sharding wrapper
        # expects to run from its own runfiles cwd, while workspace_root_test
        # deliberately changes cwd so Insta sees Cargo-like snapshot paths.
        rust_test(
            name = unit_test_binary,
            crate = name,
            crate_features = crate_features,
            compile_data = unit_test_srcs,
            deps = all_crate_deps(normal = True, normal_dev = True) + maybe_deps + deps_extra,
            # Unit tests also compile to standalone Windows executables, so
            # keep their stack reserve aligned with binaries and integration
            # tests under gnullvm.
            # Bazel has emitted both `codex-rs/<crate>/...` and
            # `../codex-rs/<crate>/...` paths for `file!()`. Strip either
            # prefix so the workspace-root launcher sees Cargo-like metadata
            # such as `tui/src/...`.
            rustc_flags = rustc_flags_extra + WINDOWS_RUSTC_LINK_FLAGS + [
                "--remap-path-prefix=../codex-rs=",
                "--remap-path-prefix=codex-rs=",
            ],
            rustc_env = test_rustc_env,
            data = test_data_extra + [binary for binary in extra_binaries if binary not in test_data_extra],
            tags = test_tags + ["manual"],
            version = crate_version,
        )

        unit_test_kwargs = {}
        if unit_test_args:
            unit_test_kwargs["args"] = unit_test_args
        if unit_test_timeout:
            unit_test_kwargs["timeout"] = unit_test_timeout
        if unit_test_shard_count:
            unit_test_kwargs["shard_count"] = unit_test_shard_count
            unit_test_kwargs["flaky"] = True

        _partitioned_workspace_test(
            name = unit_test_name,
            local_cases = local_linux_cases.get(unit_test_name, []),
            env = test_env | unit_test_env,
            python_runtime = _test_python_runtime(linux_python_tests, unit_test_name),
            runfile_env = {
                binary: "CARGO_BIN_EXE_" + Label(binary).name
                for binary in extra_binaries
            },
            test_bin = ":" + unit_test_binary,
            workspace_root_marker = "//codex-rs/utils/cargo-bin:repo_root.marker",
            tags = test_tags,
            **unit_test_kwargs
        )

        maybe_deps += [name]

    sanitized_binaries = []
    cargo_env = {}
    cargo_env_runfiles = {}
    for binary, main in binaries.items():
        #binary = binary.replace("-", "_")
        sanitized_binaries.append(binary)
        cargo_env_runfiles[":" + binary] = "CARGO_BIN_EXE_" + binary
        cargo_env["CARGO_BIN_EXE_" + binary] = "$(rlocationpath :%s)" % binary
        rust_binary(
            name = binary,
            crate_name = binary.replace("-", "_"),
            crate_root = main,
            deps = all_crate_deps() + maybe_deps + deps_extra,
            edition = crate_edition,
            # Scope each binary's compile data and linker flags to its generated
            # rust_binary so they do not affect sibling binaries.
            compile_data = binary_compile_data_extra.get(binary, []) + select({
                "@platforms//os:macos": ["//bazel/tools:dsymutil"],
                "//conditions:default": [],
            }),
            rustc_flags = rustc_flags_extra + binary_rustc_flags_extra.get(binary, []) + WINDOWS_RUSTC_LINK_FLAGS,
            rustc_env = select({
                "@platforms//os:macos": rustc_env | {"PATH": "$${pwd}/bazel/tools:/bin:/usr/bin:/usr/local/bin"},
                "//conditions:default": rustc_env,
            }),
            # Keep stamp = 0: rules_rust otherwise makes stable-status.txt and
            # volatile-status.txt compiler inputs, even though we only consume
            # STABLE_GIT_COMMIT. BUILD_USER and BUILD_HOST vary across developers
            # and CI workers, while BUILD_TIMESTAMP varies across builds; these
            # unrelated values prevent remote cache reuse for the same commit.
            # Isolate status inputs in build-commit-env's cheap action so its
            # output, and hence this compiler input, changes only with the commit.
            rustc_env_files = ["//bazel/build-info:build-commit-env"] if binary in binaries_with_build_commit else [],
            srcs = native.glob(["src/**/*.rs"], exclude = [main] + unit_test_srcs, allow_empty = True) + [main],
            testonly = binary in test_only_binaries,
            stamp = 0,
            version = crate_version,
            visibility = ["//visibility:public"],
        )

        binary_unit_test_name = binary + "-bin-unit-tests"
        binary_unit_test_binary = binary_unit_test_name + "-bin"
        binary_unit_test_shard_count = _test_shard_count(test_shard_counts, binary_unit_test_name)

        # Keep the Rust test manual so the repo-root wrapper owns filtering and
        # sharding while Clippy can still discover the underlying test crate.
        rust_test(
            name = binary_unit_test_binary,
            crate = ":" + binary,
            crate_features = crate_features,
            compile_data = unit_test_srcs,
            deps = all_crate_deps(normal_dev = True),
            rustc_flags = rustc_flags_extra + WINDOWS_RUSTC_LINK_FLAGS + [
                "--remap-path-prefix=../codex-rs=",
                "--remap-path-prefix=codex-rs=",
            ],
            rustc_env = test_rustc_env,
            data = test_data_extra,
            tags = test_tags + ["manual"],
            version = crate_version,
        )

        binary_unit_test_kwargs = {}
        if unit_test_args:
            binary_unit_test_kwargs["args"] = unit_test_args
        if unit_test_timeout:
            binary_unit_test_kwargs["timeout"] = unit_test_timeout
        if binary_unit_test_shard_count:
            binary_unit_test_kwargs["shard_count"] = binary_unit_test_shard_count
            binary_unit_test_kwargs["flaky"] = True

        workspace_root_test(
            name = binary_unit_test_name,
            env = test_env,
            windows_runtime = binary_unit_test_windows_runtime,
            test_bin = ":" + binary_unit_test_binary,
            workspace_root_marker = "//codex-rs/utils/cargo-bin:repo_root.marker",
            target_compatible_with = binary_test_target_compatible_with,
            tags = test_tags,
            **binary_unit_test_kwargs
        )

    for binary_label in extra_binaries:
        sanitized_binaries.append(binary_label)
        binary = Label(binary_label).name
        cargo_env_runfiles[binary_label] = "CARGO_BIN_EXE_" + binary
        cargo_env["CARGO_BIN_EXE_" + binary] = "$(rlocationpath %s)" % binary_label

    integration_test_binaries = sanitized_binaries
    integration_test_cargo_env = cargo_env
    integration_test_cargo_env_runfiles = cargo_env_runfiles
    integration_test_files = native.glob(["tests/**"], allow_empty = True)

    # Fixtures and snapshots are runtime data. Only Rust modules and explicitly
    # embedded resources should invalidate integration-test compilation.
    integration_compile_files = native.glob(["tests/**/*.rs"], allow_empty = True)
    integration_test_data_extra = [
        data
        for data in test_data_extra
        if data not in cargo_env_runfiles and data not in integration_test_files
    ]
    non_windows_sanitized_binaries = []
    non_windows_cargo_env = {}
    non_windows_cargo_env_runfiles = {}
    if extra_binaries_non_windows:
        for binary_label in extra_binaries_non_windows:
            non_windows_sanitized_binaries.append(binary_label)
            binary = Label(binary_label).name
            non_windows_cargo_env_runfiles[binary_label] = "CARGO_BIN_EXE_" + binary
            non_windows_cargo_env["CARGO_BIN_EXE_" + binary] = "$(rlocationpath %s)" % binary_label

        integration_test_binaries = sanitized_binaries + select({
            "@platforms//os:windows": [],
            "//conditions:default": non_windows_sanitized_binaries,
        })
        integration_test_cargo_env = select({
            "@platforms//os:windows": cargo_env,
            "//conditions:default": cargo_env | non_windows_cargo_env,
        })
        integration_test_cargo_env_runfiles = select({
            "@platforms//os:windows": cargo_env_runfiles,
            "//conditions:default": cargo_env_runfiles | non_windows_cargo_env_runfiles,
        })

    wine_host_binaries = {
        env_var.removeprefix("CARGO_BIN_EXE_"): binary_label
        for binary_label, env_var in (cargo_env_runfiles | non_windows_cargo_env_runfiles).items()
    }

    integration_test_kwargs = {}
    if integration_test_args:
        integration_test_kwargs["args"] = integration_test_args
    if integration_test_timeout:
        integration_test_kwargs["timeout"] = integration_test_timeout

    for test in native.glob(["tests/*.rs"], allow_empty = True):
        test_file_stem = test.removeprefix("tests/").removesuffix(".rs")
        test_crate_name = test_file_stem.replace("-", "_")
        test_name = name + "-" + test_file_stem.replace("/", "-")
        if not test_name.endswith("-test"):
            test_name += "-test"
        windows_cross_test_binary = test_name + "-windows-cross-bin"

        test_kwargs = {}
        test_kwargs.update(integration_test_kwargs)
        test_shard_count = _test_shard_count(test_shard_counts, test_name)
        if test_shard_count:
            # Put Bazel sharding on the label users/CI invoke. Do not set
            # rules_rust's experimental_enable_sharding on the Rust test
            # binary: that creates an intermediate wrapper that expects a
            # symlink runfiles tree, while this repo intentionally runs with
            # --noenable_runfiles and usually has only a runfiles manifest.
            test_kwargs["shard_count"] = test_shard_count
            test_kwargs["flaky"] = True

        integration_test_binary = test_name + "-bin"
        execution_tags = integration_test_tags.get(test_name, [])
        use_test_launcher = test_shard_count or execution_tags or test_name in linux_python_tests or test_name in local_linux_cases or test_name in exclusive_linux_cases

        # There are four generated integration-test shapes:
        #
        # 1. Unsharded native tests keep the plain rust_test label for minimal
        #    churn and the usual rules_rust Cargo-like environment.
        # 2. Tests with shards, execution tags, or Python use a manual rust_test
        #    binary plus an outer workspace_root_test. The launcher resolves
        #    the binary through runfiles, handles sharding, and keeps test
        #    execution tags off compilation and lint actions.
        # 3. Windows cross tests always use the workspace_root_test wrapper so
        #    runfile env vars become Windows-native absolute paths before the
        #    Rust process starts.
        # 4. Wine-exec tests reuse the native Rust test binary behind a shared
        #    Linux runner. The runner starts the cross-built Windows exec server
        #    under pinned Wine, injects its URL into the test environment, and
        #    owns cleanup. The outer workspace_root_test resolves the runner,
        #    test, and server from runfiles, sets a Cargo-like cwd, and applies
        #    the native test's shard count.
        if use_test_launcher:
            # This target is intentionally a binary-like helper, not the public
            # test target. The wrapper below owns cwd setup, runfile env
            # materialization, sharding, and flaky retry behavior.
            rust_test(
                name = integration_test_binary,
                crate_name = test_crate_name,
                crate_root = test,
                srcs = [test],
                data = integration_test_files + integration_test_binaries + integration_test_data_extra,
                compile_data = integration_compile_files + integration_compile_data_extra,
                deps = all_crate_deps(normal = True, normal_dev = True) + maybe_deps + deps_extra,
                # Bazel has emitted both `codex-rs/<crate>/...` and
                # `../codex-rs/<crate>/...` paths for `file!()`. Strip either
                # prefix so Insta records Cargo-like metadata such as `core/tests/...`.
                rustc_flags = rustc_flags_extra + WINDOWS_RUSTC_LINK_FLAGS + [
                    "--remap-path-prefix=../codex-rs=",
                    "--remap-path-prefix=codex-rs=",
                ],
                rustc_env = test_rustc_env,
                target_compatible_with = WINDOWS_GNULLVM_INCOMPATIBLE,
                tags = test_tags + ["manual"],
                version = crate_version,
            )

            _partitioned_workspace_test(
                name = test_name,
                local_cases = local_linux_cases.get(test_name, []),
                exclusive_cases = exclusive_linux_cases.get(test_name, []),
                # Unsharded rust_test binaries can embed paths relative to
                # Bazel's runfiles workspace. Preserve that working directory.
                chdir_workspace_root = bool(test_shard_count),
                env = test_env,
                python_runtime = _test_python_runtime(linux_python_tests, test_name),
                # CARGO_BIN_EXE_* values are rlocation paths at analysis time.
                # The launcher rewrites them to absolute paths at execution
                # time so tests keep working after chdir_workspace_root and on
                # manifest-only platforms.
                runfile_env = integration_test_cargo_env_runfiles,
                test_bin = ":" + integration_test_binary,
                test_threads = test_threads,
                workspace_root_marker = "//codex-rs/utils/cargo-bin:repo_root.marker",
                target_compatible_with = WINDOWS_GNULLVM_INCOMPATIBLE,
                tags = test_tags + execution_tags,
                **test_kwargs
            )
        else:
            # For unsharded tests, the direct rust_test rule is still fine:
            # there is no rules_rust sharding wrapper to bypass, and env can
            # use rlocation paths directly because the test starts under
            # Bazel's normal test environment.
            rust_test(
                name = test_name,
                crate_name = test_crate_name,
                crate_root = test,
                srcs = [test],
                data = integration_test_files + integration_test_binaries + integration_test_data_extra,
                compile_data = integration_compile_files + integration_compile_data_extra,
                deps = all_crate_deps(normal = True, normal_dev = True) + maybe_deps + deps_extra,
                # Bazel has emitted both `codex-rs/<crate>/...` and
                # `../codex-rs/<crate>/...` paths for `file!()`. Strip either
                # prefix so Insta records Cargo-like metadata such as `core/tests/...`.
                rustc_flags = rustc_flags_extra + WINDOWS_RUSTC_LINK_FLAGS + [
                    "--remap-path-prefix=../codex-rs=",
                    "--remap-path-prefix=codex-rs=",
                ],
                rustc_env = test_rustc_env,
                env = integration_test_cargo_env,
                target_compatible_with = WINDOWS_GNULLVM_INCOMPATIBLE,
                tags = test_tags,
                version = crate_version,
                **test_kwargs
            )

        if run_tests_with_wine_exec:
            wine_test_name = test_name.removesuffix("-test") + "-wine-exec-test"
            native_test_binary = ":" + (integration_test_binary if use_test_launcher else test_name)
            wine_test_binaries = dict(wine_host_binaries)

            wine_exec_server = wine_test_name + "-windows-exec-server"
            foreign_platform_binary(
                name = wine_exec_server,
                binary = "//codex-rs/exec-server/testing:exec-server",
                extra_rustc_flags = WINDOWS_GNULLVM_RUSTC_LINK_FLAGS,
                platform = "//:windows_x86_64_gnullvm",
                tags = ["manual"],
                target_compatible_with = [
                    "@platforms//cpu:x86_64",
                    "@platforms//os:linux",
                ],
                testonly = True,
                visibility = ["//visibility:private"],
            )
            wine_test_binaries["wine-windows-exec-server"] = ":" + wine_exec_server
            wine_runtime = wine_test_runtime(wine_test_binaries)
            wine_runfile_env = dict(wine_runtime.runfile_env)
            wine_runfile_env[native_test_binary] = "CODEX_WINE_EXEC_TEST_BINARY"

            wine_test_kwargs = {}
            wine_test_kwargs.update(integration_test_kwargs)
            if test_shard_count:
                wine_test_kwargs["shard_count"] = test_shard_count
                wine_test_kwargs["flaky"] = True

            # The Wine runner is a binary rather than a rust_test, but it still
            # needs a Cargo-like cwd, Bazel sharding, and absolute runfile paths.
            # `workspace_root_test` establishes all three before Wine starts.
            _partitioned_workspace_test(
                name = wine_test_name,
                local_cases = local_linux_cases.get(wine_test_name, []),
                data = wine_runtime.data,
                env = test_env,
                python_runtime = _test_python_runtime(linux_python_tests, test_name),
                runfile_env = wine_runfile_env,
                test_bin = "//codex-rs/exec-server/testing:wine-exec-test-runner",
                workspace_root_marker = "//codex-rs/utils/cargo-bin:repo_root.marker",
                target_compatible_with = WINE_TEST_TARGET_COMPATIBLE_WITH,
                # This wrapper has no Rust sources and transitions a data
                # dependency to a Windows toolchain the lint does not register.
                tags = test_tags + ["no-argument-comment-lint"],
                **wine_test_kwargs
            )

        windows_cross_test_kwargs = {}
        windows_cross_test_kwargs.update(integration_test_kwargs)
        if test_shard_count:
            windows_cross_test_kwargs["shard_count"] = test_shard_count
            windows_cross_test_kwargs["flaky"] = True

        rust_test(
            name = windows_cross_test_binary,
            crate_name = test_crate_name,
            crate_root = test,
            srcs = [test],
            data = integration_test_files + integration_test_binaries + integration_test_data_extra,
            compile_data = integration_compile_files + integration_compile_data_extra,
            deps = all_crate_deps(normal = True, normal_dev = True) + maybe_deps + deps_extra,
            rustc_flags = rustc_flags_extra + WINDOWS_RUSTC_LINK_FLAGS + [
                "--remap-path-prefix=../codex-rs=",
                "--remap-path-prefix=codex-rs=",
            ],
            rustc_env = test_rustc_env,
            env = integration_test_cargo_env,
            target_compatible_with = WINDOWS_GNULLVM_ONLY,
            tags = test_tags + ["manual"],
            version = crate_version,
        )

        workspace_root_test(
            name = test_name + "-windows-cross",
            chdir_workspace_root = False,
            env = integration_test_cargo_env,
            runfile_env = integration_test_cargo_env_runfiles,
            test_bin = ":" + windows_cross_test_binary,
            workspace_root_marker = "//codex-rs/utils/cargo-bin:repo_root.marker",
            target_compatible_with = WINDOWS_GNULLVM_ONLY,
            tags = test_tags,
            **windows_cross_test_kwargs
        )

def _partitioned_workspace_test(name, local_cases, env, tags, exclusive_cases = [], **kwargs):
    """Share one binary between complementary Linux test launchers."""
    if not local_cases and not exclusive_cases:
        workspace_root_test(name = name, env = env, tags = tags, **kwargs)
        return

    if any([case in local_cases for case in exclusive_cases]):
        fail("{} has overlapping local and exclusive test cases".format(name))
    cases = ",".join(local_cases + exclusive_cases)
    workspace_root_test(
        name = name,
        env = select({
            "@platforms//os:linux": env | {"CODEX_BAZEL_EXCLUDE_CASES": cases},
            "//conditions:default": env,
        }),
        tags = tags,
        **kwargs
    )

    # Keep the Wine constraints and any runtime arguments. The local subset
    # is small enough to run in one action instead of duplicating all shards.
    local_kwargs = dict(kwargs)
    local_kwargs.pop("shard_count", None)
    if name.endswith("-wine-exec-test"):
        compatible = WINE_TEST_TARGET_COMPATIBLE_WITH
    else:
        compatible = ["@platforms//os:linux"]
    local_kwargs["target_compatible_with"] = compatible
    if local_cases:
        workspace_root_test(
            name = name + "-linux-local",
            env = env | {"CODEX_BAZEL_INCLUDE_CASES": ",".join(local_cases)},
            tags = tags + ["no-remote-exec"],
            **local_kwargs
        )
    if exclusive_cases:
        # Run alone locally and stay eligible for remote suites that filter out "exclusive".
        exclusive_kwargs = dict(local_kwargs)
        exclusive_kwargs.pop("flaky", None)
        exclusive_kwargs["test_threads"] = 1
        workspace_root_test(
            name = name + "-linux-exclusive",
            env = env | {"CODEX_BAZEL_INCLUDE_CASES": ",".join(exclusive_cases)},
            tags = tags + ["exclusive-if-local"],
            **exclusive_kwargs
        )

def _test_python_runtime(linux_python_tests, test_name):
    if test_name not in linux_python_tests:
        return None
    return select({
        "@platforms//os:linux": "@python_3_12//:py3_runtime",
        "//conditions:default": None,
    })

def _test_shard_count(test_shard_counts, test_name):
    shard_count = test_shard_counts.get(test_name)
    if shard_count == None:
        return None

    if shard_count < 1:
        fail("test_shard_counts[{}] must be a positive integer".format(test_name))

    return shard_count
