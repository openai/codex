#!/usr/bin/env python3

import argparse
import importlib.util
import json
import platform
import re
import runpy
import shutil
import subprocess
import sys
import tarfile
import tempfile
import types
import typing
from dataclasses import dataclass
from functools import partial
from pathlib import Path
from typing import Any, Callable, Sequence, get_args, get_origin

_SDK_PYTHON_ROOT = str(Path(__file__).resolve().parents[1])
if _SDK_PYTHON_ROOT not in sys.path:
    sys.path.insert(0, _SDK_PYTHON_ROOT)

from release_version import normalize_codex_version  # noqa: E402

SDK_DISTRIBUTION_NAME = "openai-codex"
RUNTIME_DISTRIBUTION_NAME = "openai-codex-cli-bin"
RUNTIME_PACKAGE_ROOT = Path("src") / "codex_cli_bin"
CODEX_PACKAGE_METADATA = "codex-package.json"


def repo_root() -> Path:
    return Path(__file__).resolve().parents[3]


def sdk_root() -> Path:
    return repo_root() / "sdk" / "python"


def python_runtime_root() -> Path:
    return repo_root() / "sdk" / "python-runtime"


def schema_bundle_path(schema_dir: Path) -> Path:
    """Return the aggregate v2 app-server schema bundle."""
    return schema_dir / "codex_app_server_protocol.v2.schemas.json"


def _is_windows() -> bool:
    return platform.system().lower().startswith("win")


def runtime_binary_name() -> str:
    return "codex.exe" if _is_windows() else "codex"


def runtime_code_mode_host_name() -> str:
    return "codex-code-mode-host.exe" if _is_windows() else "codex-code-mode-host"


def staged_runtime_package_root(root: Path) -> Path:
    return root / RUNTIME_PACKAGE_ROOT


def run(cmd: list[str], cwd: Path) -> None:
    subprocess.run(cmd, cwd=str(cwd), check=True)


def run_python_module(module: str, args: list[str], cwd: Path) -> None:
    run([sys.executable, "-m", module, *args], cwd)


def _copy_package_tree(src: Path, dst: Path) -> None:
    if dst.exists():
        if dst.is_dir():
            shutil.rmtree(dst)
        else:
            dst.unlink()
    shutil.copytree(
        src,
        dst,
        ignore=shutil.ignore_patterns(
            ".venv",
            ".venv2",
            ".pytest_cache",
            "__pycache__",
            "build",
            "dist",
            "*.pyc",
        ),
    )


def _rewrite_project_version(pyproject_text: str, version: str) -> str:
    updated, count = re.subn(
        r'^version = "[^"]+"$',
        f'version = "{version}"',
        pyproject_text,
        count=1,
        flags=re.MULTILINE,
    )
    if count != 1:
        raise RuntimeError("Could not rewrite project version in pyproject.toml")
    return updated


def _rewrite_runtime_platform_tag(pyproject_text: str, platform_tag: str) -> str:
    section = "[tool.hatch.build.targets.wheel.hooks.custom]"
    section_index = pyproject_text.find(section)
    if section_index == -1:
        raise RuntimeError("Could not find runtime wheel custom hook config")

    next_section_index = pyproject_text.find("\n[", section_index + len(section))
    if next_section_index == -1:
        section_text = pyproject_text[section_index:]
        tail = ""
    else:
        section_text = pyproject_text[section_index:next_section_index]
        tail = pyproject_text[next_section_index:]

    updated_section, count = re.subn(
        r'^platform-tag = "[^"]*"$',
        f'platform-tag = "{platform_tag}"',
        section_text,
        count=1,
        flags=re.MULTILINE,
    )
    if count == 0:
        updated_section = section_text.rstrip() + f'\nplatform-tag = "{platform_tag}"\n'

    return pyproject_text[:section_index] + updated_section + tail


def _rewrite_project_name(pyproject_text: str, name: str) -> str:
    updated, count = re.subn(
        r'^name = "[^"]+"$',
        f'name = "{name}"',
        pyproject_text,
        count=1,
        flags=re.MULTILINE,
    )
    if count != 1:
        raise RuntimeError("Could not rewrite project name in pyproject.toml")
    return updated


def stage_python_sdk_package(
    staging_dir: Path,
    sdk_version: str,
    codex_version: str | None = None,
) -> Path:
    package_version = normalize_codex_version(sdk_version)
    _copy_package_tree(sdk_root(), staging_dir)
    sdk_bin_dir = staging_dir / "src" / "openai_codex" / "bin"
    if sdk_bin_dir.exists():
        shutil.rmtree(sdk_bin_dir)

    pyproject_path = staging_dir / "pyproject.toml"
    pyproject_text = pyproject_path.read_text()
    pyproject_text = _rewrite_project_name(pyproject_text, SDK_DISTRIBUTION_NAME)
    pyproject_text = _rewrite_project_version(pyproject_text, package_version)
    if codex_version is not None:
        runtime_version = normalize_codex_version(codex_version)
        pyproject_text, count = re.subn(
            rf'"{re.escape(RUNTIME_DISTRIBUTION_NAME)}==[^"]+"',
            f'"{RUNTIME_DISTRIBUTION_NAME}=={runtime_version}"',
            pyproject_text,
        )
        if count != 1:
            raise RuntimeError(
                f"Expected exactly one {RUNTIME_DISTRIBUTION_NAME} dependency pin "
                "in sdk/python/pyproject.toml"
            )
    runtime_versions = re.findall(
        rf'"{re.escape(RUNTIME_DISTRIBUTION_NAME)}==([^"]+)"', pyproject_text
    )
    if len(runtime_versions) != 1:
        raise RuntimeError("Expected exactly one pinned Codex runtime dependency")
    requirements = runpy.run_path(sdk_root() / "src/openai_codex/_runtime_requirements.py")
    try:
        requirements["require_runtime_version"](runtime_versions[0])
    except ValueError as exc:
        raise RuntimeError(f"Cannot package the Python SDK: {exc}") from exc
    pyproject_path.write_text(pyproject_text)
    return staging_dir


def stage_python_runtime_package(
    staging_dir: Path,
    codex_version: str,
    package_source: Path,
    platform_tag: str | None = None,
) -> Path:
    if package_source.is_dir():
        source = package_source.resolve()
        destination = staging_dir.resolve()
        if source.is_relative_to(destination) or destination.is_relative_to(source):
            raise RuntimeError("Codex package and runtime staging directories must not overlap")
        for path in package_source.rglob("*"):
            if path.is_symlink() or not (path.is_file() or path.is_dir()):
                raise RuntimeError(f"Expected a regular Codex package entry: {path}")

    package_version = normalize_codex_version(codex_version)
    _copy_package_tree(python_runtime_root(), staging_dir)

    pyproject_path = staging_dir / "pyproject.toml"
    pyproject_text = pyproject_path.read_text()
    pyproject_text = _rewrite_project_name(pyproject_text, RUNTIME_DISTRIBUTION_NAME)
    pyproject_text = _rewrite_project_version(pyproject_text, package_version)
    if platform_tag is not None:
        pyproject_text = _rewrite_runtime_platform_tag(pyproject_text, platform_tag)
    pyproject_path.write_text(pyproject_text)

    runtime_package_root = staged_runtime_package_root(staging_dir)
    if package_source.is_dir():
        shutil.copytree(package_source, runtime_package_root, dirs_exist_ok=True)
        _validate_codex_package_layout(runtime_package_root, package_source)
    else:
        _extract_codex_package_archive(package_source, runtime_package_root)
    return staging_dir


def _extract_codex_package_archive(package_archive: Path, runtime_package_root: Path) -> None:
    if not package_archive.name.endswith(".tar.gz"):
        raise RuntimeError(f"Expected a .tar.gz Codex package archive: {package_archive}")

    runtime_package_root.mkdir(parents=True, exist_ok=True)
    with tarfile.open(package_archive, "r:gz") as archive:
        try:
            archive.extractall(runtime_package_root, filter="data")
        except TypeError:
            archive.extractall(runtime_package_root)

    _validate_codex_package_layout(runtime_package_root, package_archive)


def _validate_codex_package_layout(package_dir: Path, package_source: Path) -> None:
    missing_entries = []
    if not (package_dir / CODEX_PACKAGE_METADATA).is_file():
        missing_entries.append(CODEX_PACKAGE_METADATA)
    for entry in ("bin", "codex-resources", "codex-path"):
        if not (package_dir / entry).is_dir():
            missing_entries.append(entry)
    package_binary = package_dir / "bin" / runtime_binary_name()
    if not package_binary.is_file():
        missing_entries.append(str(Path("bin") / runtime_binary_name()))
    code_mode_host = package_dir / "bin" / runtime_code_mode_host_name()
    if not code_mode_host.is_file():
        missing_entries.append(str(Path("bin") / runtime_code_mode_host_name()))
    if missing_entries:
        missing = ", ".join(missing_entries)
        raise RuntimeError(f"Missing Codex package layout entries in {package_source}: {missing}")


def _flatten_string_enum_one_of(definition: dict[str, Any]) -> bool:
    branches = definition.get("oneOf")
    if not isinstance(branches, list) or not branches:
        return False

    enum_values: list[str] = []
    for branch in branches:
        if not isinstance(branch, dict):
            return False
        if branch.get("type") != "string":
            return False

        enum = branch.get("enum")
        if not isinstance(enum, list) or len(enum) != 1 or not isinstance(enum[0], str):
            return False

        extra_keys = set(branch) - {"type", "enum", "description", "title"}
        if extra_keys:
            return False

        enum_values.append(enum[0])

    description = definition.get("description")
    title = definition.get("title")
    definition.clear()
    definition["type"] = "string"
    definition["enum"] = enum_values
    if isinstance(description, str):
        definition["description"] = description
    if isinstance(title, str):
        definition["title"] = title
    return True


def _normalize_open_ended_enum(definition: dict[str, Any]) -> None:
    variants = definition.pop("oneOf", definition.get("anyOf", []))
    definition["anyOf"] = [
        variant
        for variant in variants
        if "enum" in variant or variant.get("type") not in ("string", ["string", "object"])
    ]
    object_fallback = {"type": "object", "additionalProperties": {}}
    if object_fallback not in definition["anyOf"]:
        definition["anyOf"].append(object_fallback)


DISCRIMINATOR_KEYS = ("type", "method", "mode", "state", "status", "role", "reason")


def _to_pascal_case(value: str) -> str:
    parts = re.split(r"[^0-9A-Za-z]+", value)
    compact = "".join(part[:1].upper() + part[1:] for part in parts if part)
    return compact or "Value"


def _string_literal(value: Any) -> str | None:
    if not isinstance(value, dict):
        return None
    const = value.get("const")
    if isinstance(const, str):
        return const

    enum = value.get("enum")
    if isinstance(enum, list) and enum and len(enum) == 1 and isinstance(enum[0], str):
        return enum[0]
    return None


def _enum_literals(value: Any) -> list[str] | None:
    if not isinstance(value, dict):
        return None
    enum = value.get("enum")
    if not isinstance(enum, list) or not enum or not all(isinstance(item, str) for item in enum):
        return None
    return list(enum)


def _literal_from_property(props: dict[str, Any], key: str) -> str | None:
    return _string_literal(props.get(key))


def _variant_definition_name(base: str, variant: dict[str, Any]) -> str | None:
    # datamodel-code-generator invents numbered helper names for inline union
    # branches unless they carry a stable, unique title up front. We derive
    # those titles from the branch discriminator or other identifying shape.
    props = variant.get("properties")
    if isinstance(props, dict):
        # Preserve explicit titles for kind-tagged unions without renaming older SDK types.
        kind = _literal_from_property(props, "kind")
        if kind is not None and variant.get("title") == f"{_to_pascal_case(kind)}{base}":
            return variant["title"]

        for key in DISCRIMINATOR_KEYS:
            literal = _literal_from_property(props, key)
            if literal is None:
                continue
            pascal = _to_pascal_case(literal)
            if base == "ClientRequest":
                return f"{pascal}Request"
            if base == "ServerRequest":
                return f"{pascal}ServerRequest"
            if base == "ClientNotification":
                return f"{pascal}ClientNotification"
            if base == "ServerNotification":
                return f"{pascal}ServerNotification"
            if base == "EventMsg":
                return f"{pascal}EventMsg"
            return f"{pascal}{base}"

        if len(props) == 1:
            key = next(iter(props))
            pascal = _string_literal(props[key])
            return f"{_to_pascal_case(pascal or key)}{base}"

    required = variant.get("required")
    if isinstance(required, list) and len(required) == 1 and isinstance(required[0], str):
        return f"{_to_pascal_case(required[0])}{base}"

    enum_literals = _enum_literals(variant)
    if enum_literals is not None:
        if len(enum_literals) == 1:
            return f"{_to_pascal_case(enum_literals[0])}{base}"
        return f"{base}Value"

    return None


def _variant_collision_key(base: str, variant: dict[str, Any], generated_name: str) -> str:
    parts = [f"base={base}", f"generated={generated_name}"]
    props = variant.get("properties")
    if isinstance(props, dict):
        for key in DISCRIMINATOR_KEYS:
            literal = _literal_from_property(props, key)
            if literal is not None:
                parts.append(f"{key}={literal}")
        if len(props) == 1:
            parts.append(f"only_property={next(iter(props))}")

    required = variant.get("required")
    if isinstance(required, list) and len(required) == 1 and isinstance(required[0], str):
        parts.append(f"required_only={required[0]}")

    enum_literals = _enum_literals(variant)
    if enum_literals is not None:
        parts.append(f"enum={'|'.join(enum_literals)}")

    return "|".join(parts)


def _annotate_variant_list(variants: list[Any], base: str | None) -> None:
    seen = {
        variant["title"]
        for variant in variants
        if isinstance(variant, dict) and isinstance(variant.get("title"), str)
    }

    for variant in variants:
        if not isinstance(variant, dict):
            continue

        variant_name = variant.get("title")
        generated_name = _variant_definition_name(base, variant) if base else None
        if generated_name is not None and (
            not isinstance(variant_name, str)
            or "/" in variant_name
            or variant_name != generated_name
        ):
            # Titles like `Thread/startedNotification` sanitize poorly in
            # Python, and envelope titles like `ErrorNotification` collide
            # with their payload model names. Rewrite them before codegen so
            # we get `ThreadStartedServerNotification` instead of `...1`.
            if generated_name in seen and variant_name != generated_name:
                raise RuntimeError(
                    "Variant title naming collision detected: "
                    f"{_variant_collision_key(base or '<root>', variant, generated_name)}"
                )
            variant["title"] = generated_name
            seen.add(generated_name)
            variant_name = generated_name

        _annotate_schema(variant, base)
        # A titled inline union becomes a separate RootModel. Keep its variants
        # directly accessible on the enclosing SDK union.
        if "oneOf" in variant or "anyOf" in variant or _string_literal(variant) is not None:
            variant.pop("title", None)


def _annotate_schema(value: Any, base: str | None = None) -> None:
    if isinstance(value, list):
        for item in value:
            _annotate_schema(item, base)
        return

    if not isinstance(value, dict):
        return

    # The titles describe fields. Passing them to the generator as inline model
    # names would change discriminator values from strings into RootModels.
    owner = value.get("title")
    props = value.get("properties")
    if isinstance(owner, str) and isinstance(props, dict):
        for key in DISCRIMINATOR_KEYS:
            prop = props.get(key)
            if isinstance(prop, dict) and _string_literal(prop) is not None:
                prop["x-title"] = prop.pop("title", f"{owner}{_to_pascal_case(key)}")

    one_of = value.get("oneOf")
    if isinstance(one_of, list):
        # Walk nested unions recursively so every inline branch gets the same
        # title normalization treatment before we hand the bundle to Python
        # codegen.
        _annotate_variant_list(one_of, base)

    any_of = value.get("anyOf")
    if isinstance(any_of, list):
        _annotate_variant_list(any_of, base)

    definitions = value.get("definitions")
    if isinstance(definitions, dict):
        for name, schema in definitions.items():
            _annotate_schema(schema, name if isinstance(name, str) else base)

    defs = value.get("$defs")
    if isinstance(defs, dict):
        for name, schema in defs.items():
            _annotate_schema(schema, name if isinstance(name, str) else base)

    for key, child in value.items():
        if key in {"oneOf", "anyOf", "definitions", "$defs"}:
            continue
        _annotate_schema(child, base)


def _make_chatgpt_account_email_nullable(schema: dict[str, Any]) -> None:
    definitions = schema.get("definitions")
    if not isinstance(definitions, dict):
        raise RuntimeError("Schema bundle is missing definitions")

    account = definitions.get("Account")
    if not isinstance(account, dict):
        raise RuntimeError("Schema bundle is missing the Account definition")

    for variant in account.get("oneOf", []):
        if not isinstance(variant, dict):
            continue
        properties = variant.get("properties")
        if not isinstance(properties, dict):
            continue
        account_type = properties.get("type")
        if not isinstance(account_type, dict) or account_type.get("enum") != ["chatgpt"]:
            continue
        email = properties.get("email")
        if not isinstance(email, dict):
            raise RuntimeError("ChatGPT account schema is missing email")
        email["type"] = ["string", "null"]
        return

    raise RuntimeError("Schema bundle is missing the ChatGPT account variant")


def _preserve_guardian_approval_path_wrappers(schema: dict[str, Any]) -> None:
    """Preserve the path wrappers accepted by the existing Python API."""
    definitions = schema.get("definitions", {})
    if not isinstance(definitions, dict):
        return
    for variant in definitions.get("GuardianApprovalReviewAction", {}).get("oneOf", []):
        properties = variant.get("properties", {})
        kind = properties.get("type", {}).get("enum")
        if kind in (["command"], ["applyPatch"]):
            properties["cwd"] = {"$ref": "#/definitions/AbsolutePathBuf"}
        if kind == ["applyPatch"]:
            properties["files"]["items"] = {"$ref": "#/definitions/AbsolutePathBuf"}


def _normalized_schema_bundle_text(schema_dir: Path) -> str:
    """Normalize the schema bundle before feeding it to the Python type generator."""
    schema = json.loads(schema_bundle_path(schema_dir).read_text())
    _make_chatgpt_account_email_nullable(schema)
    _preserve_guardian_approval_path_wrappers(schema)
    definitions = schema.get("definitions", {})
    if isinstance(definitions, dict):
        # Server-initiated requests live outside the aggregate v2 bundle.
        requests = json.loads((schema_dir / "ServerRequest.json").read_text())["definitions"]
        for name in (
            "ToolRequestUserInputOption",
            "ToolRequestUserInputQuestion",
            "ToolRequestUserInputParams",
        ):
            definitions[name] = requests[name]

        # Serde sends camelCase for these variant fields even when the schema
        # lists their Rust names. Normalize both the keys and required fields.
        wire_names = {
            "turn_id": "turnId",
            "started_at": "startedAt",
            "completed_at": "completedAt",
            "duration_ms": "durationMs",
            "item_id": "itemId",
            "handoff_id": "handoffId",
            "input_item_id": "inputItemId",
            "source_event_ids": "sourceEventIds",
        }
        for name in ("ThreadTimelineEntry", "ThreadRealtimeItem"):
            for variant in definitions.get(name, {}).get("oneOf", []):
                properties = variant.get("properties", {})
                for field, alias in wire_names.items():
                    if field in properties:
                        properties[alias] = properties.pop(field)
                if "required" in variant:
                    variant["required"] = [wire_names.get(k, k) for k in variant["required"]]

        # Pydantic represents the tagged item union as its existing nominal variant classes.
        # Give each variant the shared fields so live and persisted items parse identically.
        thread_item = definitions.get("ThreadItem", {})
        timing = thread_item.pop("properties", {})
        for variant in thread_item.get("oneOf", []):
            variant["properties"].update(timing)

        # Older SDKs accept omission for these nullable project and section IDs.
        for model, field in (
            ("Thread", "projectId"),
            ("ThreadProjectUpdatedNotification", "projectId"),
            ("ThreadSectionMoveParams", "sectionId"),
        ):
            required = definitions.get(model, {}).get("required", [])
            if field in required:
                required.remove(field)
        for name, definition in definitions.items():
            if isinstance(definition, dict):
                if name == "ReviewDelivery":
                    # Preserve ReviewDelivery.inline when only one delivery mode remains.
                    definition["x-enum-field-as-literal"] = False
                if name == "CodexErrorInfo":
                    _normalize_open_ended_enum(definition)
                _flatten_string_enum_one_of(definition)
    # Normalize the schema into something datamodel-code-generator can map to
    # stable class names instead of anonymous numbered helpers.
    _annotate_schema(schema)
    return json.dumps(schema, indent=2, sort_keys=True) + "\n"


def generate_v2_all(schema_dir: Path, *, format_output: bool = True) -> None:
    """Regenerate the Pydantic v2 protocol model module from app-server schemas."""
    out_path = sdk_root() / "src" / "openai_codex" / "generated" / "v2_all.py"
    out_dir = out_path.parent
    old_package_dir = out_dir / "v2_all"
    if old_package_dir.exists():
        shutil.rmtree(old_package_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as td:
        normalized_bundle = Path(td) / schema_bundle_path(schema_dir).name
        normalized_bundle.write_text(_normalized_schema_bundle_text(schema_dir))
        if not format_output:
            # The pinned generator accepts an empty formatter list through TOML.
            (Path(td) / "pyproject.toml").write_text("[tool.datamodel-codegen]\nformatters = []\n")
        run_python_module(
            "datamodel_code_generator",
            [
                "--input",
                str(normalized_bundle),
                "--input-file-type",
                "jsonschema",
                "--output",
                str(out_path),
                "--output-model-type",
                "pydantic_v2.BaseModel",
                "--target-python-version",
                "3.10",
                "--use-standard-collections",
                "--use-tuple-for-fixed-items",
                "--enum-field-as-literal",
                "one",
                "--field-constraints",
                "--field-extra-keys-without-x-prefix",
                "x-title",
                "--use-default-kwarg",
                "--snake-case-field",
                "--allow-population-by-field-name",
                # Once the schema prepass has assigned stable titles, tell the
                # generator to prefer those titles as the emitted class names.
                "--use-title-as-name",
                "--use-annotated",
                "--use-union-operator",
                "--disable-timestamp",
            ]
            + (["--formatters", "ruff-format"] if format_output else []),
            cwd=sdk_root() if format_output else Path(td),
        )
    _preserve_inline_media_class_names(out_path)
    _add_legacy_image_generation_thread_item_alias(out_path)
    _preserve_open_enum(out_path, "CodexErrorInfoValue", allow_empty=True)
    _preserve_open_enum(out_path, "DaybreakAvailability")
    _preserve_reasoning_effort_enum(out_path)
    _preserve_thread_source_enum(out_path)
    _preserve_open_enum(out_path, "PlanType")
    _normalize_generated_timestamps(out_path)
    _add_answer_display_fallback(out_path)


def _add_answer_display_fallback(out_path: Path) -> None:
    """Keep items readable and restricted when their display instruction is unsupported."""
    source = out_path.read_text()
    header = "class AgentMessageModeration(BaseModel):"
    if source.count(header) != 1:
        raise RuntimeError("Generated SDK is missing a unique AgentMessageModeration class")
    source = source.replace(
        "from pydantic import ", "from pydantic import ValidationError, model_validator, ", 1
    )
    validator = """
    @model_validator(mode="before")
    @classmethod
    def _read_display(cls, data: Any) -> Any:
        if not isinstance(data, dict) or "moderated" not in data or data.get("display") is None:
            return data
        try:
            return {**data, "display": AgentMessageDisplay.model_validate(data["display"])}
        except ValidationError:
            return {**data, "moderated": True, "display": None}
"""
    out_path.write_text(source.replace(header, header + "\n" + validator, 1))


def _preserve_inline_media_class_names(out_path: Path) -> None:
    """Keep the public inline class names used before file references were introduced."""
    source = out_path.read_text()
    stable_names = {
        "UrlUserInput": "ImageUserInput",
        "ImageUrlContentItem": "InputImageContentItem",
        "ImageUrlFunctionCallOutputContentItem": "InputImageFunctionCallOutputContentItem",
        "UrlUserInput1": "AudioUserInput",
        "AudioUrlContentItem": "InputAudioContentItem",
        "AudioUrlFunctionCallOutputContentItem": "InputAudioFunctionCallOutputContentItem",
    }
    for generated_name, stable_name in stable_names.items():
        if source.count(f"class {generated_name}(") != 1:
            raise RuntimeError(f"Generated SDK is missing a unique {generated_name} class")
        if re.search(rf"\b{re.escape(stable_name)}\b", source):
            raise RuntimeError(f"Generated SDK already defines {stable_name}")
        source = re.sub(rf"\b{re.escape(generated_name)}\b", stable_name, source)

    out_path.write_text(source)


def _add_legacy_image_generation_thread_item_alias(out_path: Path) -> None:
    """Keep the inline image-generation class import available after splitting the wire type."""
    source = out_path.read_text()
    class_start = source.find("class ResultThreadItem(BaseModel):")
    if class_start == -1:
        raise RuntimeError("Generated SDK is missing ResultThreadItem")
    if re.search(r"\bImageGenerationThreadItem\b", source):
        raise RuntimeError("Generated SDK already defines ImageGenerationThreadItem")
    class_end = source.find("\n\nclass ", class_start)
    if class_end == -1:
        class_end = len(source)

    alias = "\n\nImageGenerationThreadItem = ResultThreadItem\n"
    out_path.write_text(source[:class_end] + alias + source[class_end:])


def _preserve_reasoning_effort_enum(out_path: Path) -> None:
    """Keep the public effort constants while accepting future wire values."""
    source = out_path.read_text()
    class_start = source.find("class ReasoningEffort(RootModel[str]):")
    if class_start == -1:
        raise RuntimeError("Generated SDK is missing the open ReasoningEffort model")
    class_end = source.find("\n\nclass ", class_start)
    if class_end == -1:
        class_end = len(source)

    class_source = source[class_start:class_end]
    if "min_length=1" not in class_source:
        raise RuntimeError("Generated ReasoningEffort did not preserve the non-empty constraint")
    open_enum = """class ReasoningEffort(str, Enum):
    none = "none"
    minimal = "minimal"
    low = "low"
    medium = "medium"
    high = "high"
    xhigh = "xhigh"
    max = "max"
    ultra = "ultra"

    @classmethod
    def _missing_(cls, value: object) -> ReasoningEffort | None:
        if not isinstance(value, str) or not value:
            return None
        member = str.__new__(cls, value)
        member._name_ = value
        member._value_ = value
        return member
"""
    out_path.write_text(source[:class_start] + open_enum + source[class_end:])


def _preserve_thread_source_enum(out_path: Path) -> None:
    """Keep the public thread-source constants while accepting future wire values."""
    source = out_path.read_text()
    class_start = source.find("class ThreadSource(RootModel[str]):")
    if class_start == -1:
        raise RuntimeError("Generated SDK is missing the open ThreadSource model")
    class_end = source.find("\n\nclass ", class_start)
    if class_end == -1:
        class_end = len(source)

    open_enum = """class ThreadSource(str, Enum):
    user = "user"
    subagent = "subagent"
    memory_consolidation = "memory_consolidation"

    @classmethod
    def _missing_(cls, value: object) -> ThreadSource | None:
        if not isinstance(value, str):
            return None
        member = str.__new__(cls, value)
        member._name_ = value
        member._value_ = value
        return member
"""
    out_path.write_text(source[:class_start] + open_enum + source[class_end:])


def _preserve_open_enum(out_path: Path, name: str, *, allow_empty: bool = False) -> None:
    """Keep generated enum constants while accepting values from newer runtimes."""
    source = out_path.read_text()
    class_start = source.find(f"class {name}(Enum):")
    if class_start == -1:
        raise RuntimeError(f"Generated SDK is missing {name}")
    class_end = source.find("\n\nclass ", class_start)
    if class_end == -1:
        class_end = len(source)

    class_source = source[class_start:class_end]
    class_source = class_source.replace(
        f"class {name}(Enum):",
        f"class {name}(str, Enum):",
        1,
    ).rstrip()
    invalid_value = "not isinstance(value, str)"
    if not allow_empty:
        invalid_value += " or not value"
    class_source += f"""

    @classmethod
    def _missing_(cls, value: object) -> {name} | None:
        if {invalid_value}:
            return None
        member = str.__new__(cls, value)
        member._name_ = value
        member._value_ = value
        return member
"""
    out_path.write_text(source[:class_start] + class_source + source[class_end:])


def _notification_specs(schema_dir: Path) -> list[tuple[str, str]]:
    """Map each server notification method to its generated payload model class."""
    server_notifications = json.loads((schema_dir / "ServerNotification.json").read_text())
    one_of = server_notifications.get("oneOf", [])
    generated_source = (sdk_root() / "src" / "openai_codex" / "generated" / "v2_all.py").read_text()

    specs: list[tuple[str, str]] = []

    for variant in one_of:
        props = variant.get("properties", {})
        method_meta = props.get("method", {})
        params_meta = props.get("params", {})

        methods = method_meta.get("enum", [])
        if len(methods) != 1:
            continue
        method = methods[0]
        if not isinstance(method, str):
            continue

        ref = params_meta.get("$ref")
        if not isinstance(ref, str) or not ref.startswith("#/definitions/"):
            continue
        class_name = ref.split("/")[-1]
        if (
            f"class {class_name}(" not in generated_source
            and f"{class_name} =" not in generated_source
        ):
            # Skip schema variants that are not emitted into the generated v2 surface.
            continue
        specs.append((method, class_name))

    specs.sort()
    return specs


def _notification_turn_id_specs(
    schema_dir: Path,
    specs: list[tuple[str, str]],
) -> tuple[list[str], list[str]]:
    """Classify notification payloads by where their turn id is carried."""
    server_notifications = json.loads((schema_dir / "ServerNotification.json").read_text())
    definitions = server_notifications.get("definitions", {})
    if not isinstance(definitions, dict):
        return ([], [])

    direct: list[str] = []
    nested: list[str] = []
    for _, class_name in specs:
        definition = definitions.get(class_name)
        if not isinstance(definition, dict):
            continue
        props = definition.get("properties", {})
        if not isinstance(props, dict):
            continue
        if "turnId" in props:
            direct.append(class_name)
            continue
        turn = props.get("turn")
        if isinstance(turn, dict) and turn.get("$ref") == "#/definitions/Turn":
            nested.append(class_name)

    return (sorted(set(direct)), sorted(set(nested)))


def _type_tuple_source(class_names: list[str]) -> str:
    """Render a generated tuple literal for notification payload classes."""
    if not class_names:
        return "()"
    if len(class_names) == 1:
        return f"({class_names[0]},)"
    return "(\n" + "".join(f"    {class_name},\n" for class_name in class_names) + ")"


def generate_notification_registry(schema_dir: Path) -> None:
    """Regenerate notification dispatch metadata from the app-server notification schema."""
    out = sdk_root() / "src" / "openai_codex" / "generated" / "notification_registry.py"
    specs = _notification_specs(schema_dir)
    class_names = sorted({class_name for _, class_name in specs})
    if not class_names:
        raise RuntimeError("Schema did not contain any supported notification payloads")
    direct_turn_id_types, nested_turn_types = _notification_turn_id_specs(
        schema_dir,
        specs,
    )

    lines = [
        "# Auto-generated by scripts/update_sdk_artifacts.py",
        "# DO NOT EDIT MANUALLY.",
        "",
        "from __future__ import annotations",
        "",
        "from typing import TypeAlias",
        "",
        "from pydantic import BaseModel",
        "",
    ]

    for class_name in class_names:
        lines.append(f"from .v2_all import {class_name}")
    lines.extend(
        [
            "",
            "KnownNotificationPayload: TypeAlias = (",
            "    " + "\n    | ".join(class_names),
            ")",
            "",
            "NOTIFICATION_MODELS: dict[str, type[KnownNotificationPayload]] = {",
        ]
    )
    for method, class_name in specs:
        lines.append(f'    "{method}": {class_name},')
    lines.extend(
        [
            "}",
            "",
            "DIRECT_TURN_ID_NOTIFICATION_TYPES: tuple[type[BaseModel], ...] = "
            f"{_type_tuple_source(direct_turn_id_types)}",
            "",
            "NESTED_TURN_NOTIFICATION_TYPES: tuple[type[BaseModel], ...] = "
            f"{_type_tuple_source(nested_turn_types)}",
            "",
            "",
            "def notification_turn_id(payload: BaseModel) -> str | None:",
            '    """Return the turn id carried by generated notification payload metadata."""',
            "    if isinstance(payload, DIRECT_TURN_ID_NOTIFICATION_TYPES):",
            "        return payload.turn_id if isinstance(payload.turn_id, str) else None",
            "    if isinstance(payload, NESTED_TURN_NOTIFICATION_TYPES):",
            "        return payload.turn.id",
            "    return None",
            "",
        ]
    )

    out.write_text("\n".join(lines))


def _normalize_generated_timestamps(root: Path) -> None:
    timestamp_re = re.compile(r"^#\s+timestamp:\s+.+$", flags=re.MULTILINE)
    py_files = [root] if root.is_file() else sorted(root.rglob("*.py"))
    for py_file in py_files:
        content = py_file.read_text()
        normalized = timestamp_re.sub("#   timestamp: <normalized>", content)
        if normalized != content:
            py_file.write_text(normalized)


FIELD_ANNOTATION_OVERRIDES: dict[str, str] = {
    # Keep public API typed without falling back to `Any`.
    "config": "JsonObject",
    "output_schema": "JsonObject",
    "sandbox": "Sandbox",
    "sandbox_policy": "Sandbox",
}

PUBLIC_FIELD_NAMES = {
    "exclude_turns": "include_turns",
    "sandbox_policy": "sandbox",
    "service_tier_for_turn": "turn_service_tier",
    "turn_trigger": "source",
}

# Adding a protocol field must not silently add a public SDK parameter. These
# reviewed wire fields define the convenience API; protocol models stay complete.
PUBLIC_METHOD_FIELDS = {
    "ThreadStartParams": (
        "base_instructions",
        "config",
        "cwd",
        "developer_instructions",
        "ephemeral",
        "model",
        "model_provider",
        "personality",
        "sandbox",
        "service_name",
        "service_tier",
        "session_start_source",
        "thread_source",
    ),
    "ThreadListParams": (
        "archived",
        "cursor",
        "cwd",
        "limit",
        "model_providers",
        "search_term",
        "section_id",
        "sort_direction",
        "sort_key",
        "source_kinds",
        "use_state_db_only",
    ),
    "ThreadResumeParams": (
        "base_instructions",
        "config",
        "cwd",
        "developer_instructions",
        "exclude_turns",
        "model",
        "model_provider",
        "personality",
        "sandbox",
        "service_tier",
    ),
    "ThreadForkParams": (
        "base_instructions",
        "config",
        "cwd",
        "developer_instructions",
        "ephemeral",
        "exclude_turns",
        "model",
        "model_provider",
        "sandbox",
        "service_tier",
        "thread_source",
    ),
    "TurnStartParams": (
        "cwd",
        "effort",
        "model",
        "output_schema",
        "personality",
        "sandbox_policy",
        "service_tier",
        "service_tier_for_turn",
        "summary",
        "turn_trigger",
    ),
}


@dataclass(slots=True)
class PublicFieldSpec:
    wire_name: str
    py_name: str
    annotation: str
    required: bool


@dataclass(frozen=True)
class CliOps:
    generate_types: Callable[[Path], None]
    stage_python_sdk_package: Callable[[Path, str, str | None], Path]
    stage_python_runtime_package: Callable[[Path, str, Path, str | None], Path]


def _annotation_to_source(annotation: Any) -> str:
    origin = get_origin(annotation)
    if origin is typing.Annotated:
        return _annotation_to_source(get_args(annotation)[0])
    if origin in (typing.Union, types.UnionType):
        parts: list[str] = []
        for arg in get_args(annotation):
            rendered = _annotation_to_source(arg)
            if rendered not in parts:
                parts.append(rendered)
        return " | ".join(parts)
    if origin is list:
        args = get_args(annotation)
        item = _annotation_to_source(args[0]) if args else "Any"
        return f"list[{item}]"
    if origin is dict:
        args = get_args(annotation)
        key = _annotation_to_source(args[0]) if args else "str"
        val = _annotation_to_source(args[1]) if len(args) > 1 else "Any"
        return f"dict[{key}, {val}]"
    if annotation is Any or annotation is typing.Any:
        return "Any"
    if annotation is None or annotation is type(None):
        return "None"
    if isinstance(annotation, type):
        if annotation.__module__ == "builtins":
            return annotation.__name__
        return annotation.__name__
    return repr(annotation)


def _camel_to_snake(name: str) -> str:
    head = re.sub(r"(.)([A-Z][a-z]+)", r"\1_\2", name)
    return re.sub(r"([a-z0-9])([A-Z])", r"\1_\2", head).lower()


def _load_public_fields(class_name: str) -> list[PublicFieldSpec]:
    """Load only the protocol fields deliberately exposed by the public SDK."""
    module = _load_generated_v2_all_module()
    model = getattr(module, class_name)
    fields: list[PublicFieldSpec] = []
    for name in PUBLIC_METHOD_FIELDS[class_name]:
        if name not in model.model_fields:
            raise RuntimeError(f"Public SDK field {class_name}.{name} is missing from the schema")
        field = model.model_fields[name]
        required = field.is_required()
        annotation = _annotation_to_source(field.annotation)
        override = FIELD_ANNOTATION_OVERRIDES.get(name)
        if override is not None:
            annotation = override if required else f"{override} | None"
        fields.append(
            PublicFieldSpec(
                wire_name=name,
                py_name=PUBLIC_FIELD_NAMES.get(name, name),
                annotation=annotation,
                required=required,
            )
        )
    return sorted(fields, key=lambda field: field.py_name)


def _load_generated_v2_all_module() -> types.ModuleType:
    """Import the freshly generated v2_all module without importing package init."""
    module_name = "_openai_codex_generated_v2_all_for_artifacts"
    sys.modules.pop(module_name, None)
    module_path = sdk_root() / "src" / "openai_codex" / "generated" / "v2_all.py"
    spec = importlib.util.spec_from_file_location(module_name, module_path)
    if spec is None or spec.loader is None:
        raise RuntimeError(f"Failed to load generated module from {module_path}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[module_name] = module
    spec.loader.exec_module(module)
    return module


def _kw_signature_lines(fields: list[PublicFieldSpec]) -> list[str]:
    lines: list[str] = []
    for field in fields:
        default = "" if field.required else " = None"
        lines.append(f"        {field.py_name}: {field.annotation}{default},")
    return lines


def _approval_mode_start_signature_lines() -> list[str]:
    """Return the approval mode kwarg for new threads."""
    return ["        approval_mode: ApprovalMode = ApprovalMode.auto_review,"]


def _approval_mode_override_signature_lines() -> list[str]:
    """Return the optional approval mode kwarg for override-style helpers."""
    return ["        approval_mode: ApprovalMode | None = None,"]


def _approval_mode_assignment_line(helper_name: str, *, indent: str = "        ") -> str:
    """Return the local mapping from public mode to app-server params."""
    return f"{indent}approval_policy, approvals_reviewer = {helper_name}(approval_mode)"


def _approval_mode_model_arg_lines(*, indent: str = "            ") -> list[str]:
    """Return app-server approval params derived from ApprovalMode."""
    return [
        f"{indent}approval_policy=approval_policy,",
        f"{indent}approvals_reviewer=approvals_reviewer,",
    ]


def _finish_params(fields: list[PublicFieldSpec]) -> list[str]:
    """Finish the request constructor and omit convenience defaults that differ from null."""
    lines: list[str] = []
    for field in fields:
        arg = field.py_name
        if field.wire_name == "sandbox":
            arg = "_sandbox_mode(sandbox)"
        elif field.wire_name == "sandbox_policy":
            arg = "_sandbox_policy(sandbox)"
        elif field.wire_name == "exclude_turns":
            arg = "None if include_turns is None else not include_turns"
        lines.append(f"            {field.wire_name}={arg},")
    lines.append("        )")
    for field in fields:
        if field.wire_name in {"service_tier", "section_id"}:
            lines.append(f"        if {field.py_name} is None:")
            lines.append(f'            params.model_fields_set.discard("{field.wire_name}")')
    return lines


def _replace_generated_block(source: str, block_name: str, body: str) -> str:
    start_tag = f"    # BEGIN GENERATED: {block_name}"
    end_tag = f"    # END GENERATED: {block_name}"
    pattern = re.compile(rf"(?s){re.escape(start_tag)}\n.*?\n{re.escape(end_tag)}")
    replacement = f"{start_tag}\n{body.rstrip()}\n{end_tag}"
    updated, count = pattern.subn(replacement, source, count=1)
    if count != 1:
        raise RuntimeError(f"Could not update generated block: {block_name}")
    return updated


def _render_thread_factory_block(
    thread_start_fields: list[PublicFieldSpec],
    resume_fields: list[PublicFieldSpec],
    fork_fields: list[PublicFieldSpec],
) -> str:
    lines = [
        "    def thread_start(",
        "        self,",
        "        *,",
        *_approval_mode_start_signature_lines(),
        *_kw_signature_lines(thread_start_fields),
        "    ) -> Thread:",
        '        """Start a thread. Use with_tools() on the client to register tools."""',
        _approval_mode_assignment_line("_approval_mode_settings"),
        "        params = ThreadStartParams(",
        *_approval_mode_model_arg_lines(),
        *_finish_params(thread_start_fields),
        "        started = self._thread_owner._client.thread_start(params, tools=self._thread_tools)",
        "        return Thread(self._thread_owner._client, started.thread.id)",
        "",
        "    def thread_resume(",
        "        self,",
        "        thread_id: str,",
        "        *,",
        *_approval_mode_override_signature_lines(),
        *_kw_signature_lines(resume_fields),
        "    ) -> Thread:",
        '        """Resume an existing conversation thread by ID.',
        "",
        "        include_turns controls the runtime response history, not model context.",
        "        Omit it to preserve the runtime default. Use thread.read() for history.",
        "        Use with_tools() on the client to bind handlers for saved tools.",
        '        """',
        _approval_mode_assignment_line("_approval_mode_override_settings"),
        "        params = ThreadResumeParams(",
        "            thread_id=thread_id,",
        *_approval_mode_model_arg_lines(),
        *_finish_params(resume_fields),
        "        resumed = self._thread_owner._client.thread_resume(thread_id, params, tools=self._thread_tools)",
        "        return Thread(self._thread_owner._client, resumed.thread.id)",
        "",
        "    def thread_fork(",
        "        self,",
        "        thread_id: str,",
        "        *,",
        *_approval_mode_override_signature_lines(),
        *_kw_signature_lines(fork_fields),
        "    ) -> Thread:",
        '        """Create a new thread from an existing thread.',
        "",
        "        include_turns controls the runtime response history, not model context.",
        "        Omit it to preserve the runtime default. Use thread.read() for history.",
        "        Use with_tools() on the client to bind handlers for saved tools.",
        '        """',
        _approval_mode_assignment_line("_approval_mode_override_settings"),
        "        params = ThreadForkParams(",
        "            thread_id=thread_id,",
        *_approval_mode_model_arg_lines(),
        *_finish_params(fork_fields),
        "        forked = self._thread_owner._client.thread_fork(thread_id, params, tools=self._thread_tools)",
        "        return Thread(self._thread_owner._client, forked.thread.id)",
    ]
    return "\n".join(lines)


def _render_codex_block(
    thread_list_fields: list[PublicFieldSpec],
) -> str:
    lines = [
        "    def thread_list(",
        "        self,",
        "        *,",
        *_kw_signature_lines(thread_list_fields),
        "    ) -> ThreadListResponse:",
        '        """List saved conversation threads."""',
        "        params = ThreadListParams(",
        *_finish_params(thread_list_fields),
        "        return self._client.thread_list(params)",
        "",
        "    def thread_archive(self, thread_id: str) -> ThreadArchiveResponse:",
        '        """Archive a stored conversation thread."""',
        "        return self._client.thread_archive(thread_id)",
        "",
        "    def thread_unarchive(self, thread_id: str) -> Thread:",
        '        """Restore a thread and resume it on the first turn if needed."""',
        "        unarchived = self._client.thread_unarchive(thread_id)",
        "        thread = Thread(self._client, unarchived.thread.id)",
        "        thread._resume_on_turn = isinstance(unarchived.thread.status.root, NotLoadedThreadStatus)",
        "        return thread",
        "",
        "    def thread_delete(self, thread_id: str, *, confirm: Literal[True]) -> ThreadDeleteResponse:",
        '        """Permanently delete a saved thread and its spawned descendants for all clients sharing the store."""',
        "        _validate_thread_delete(thread_id, confirm)",
        "        deleted = self._client.thread_delete(thread_id)",
        "        self.thread_tags.set(thread_id)",
        "        return deleted",
    ]
    return "\n".join(lines)


def _render_async_thread_factory_block(
    thread_start_fields: list[PublicFieldSpec],
    resume_fields: list[PublicFieldSpec],
    fork_fields: list[PublicFieldSpec],
) -> str:
    lines = [
        "    async def thread_start(",
        "        self,",
        "        *,",
        *_approval_mode_start_signature_lines(),
        *_kw_signature_lines(thread_start_fields),
        "    ) -> AsyncThread:",
        '        """Start a thread. Use with_tools() on the client to register tools."""',
        "        await self._thread_owner._ensure_initialized()",
        _approval_mode_assignment_line("_approval_mode_settings"),
        "        params = ThreadStartParams(",
        *_approval_mode_model_arg_lines(),
        *_finish_params(thread_start_fields),
        "        started = await self._thread_owner._client.thread_start(params, tools=self._thread_tools)",
        "        return AsyncThread(self._thread_owner, started.thread.id)",
        "",
        "    async def thread_resume(",
        "        self,",
        "        thread_id: str,",
        "        *,",
        *_approval_mode_override_signature_lines(),
        *_kw_signature_lines(resume_fields),
        "    ) -> AsyncThread:",
        '        """Resume an existing conversation thread by ID.',
        "",
        "        include_turns controls the runtime response history, not model context.",
        "        Omit it to preserve the runtime default. Use thread.read() for history.",
        "        Use with_tools() on the client to bind handlers for saved tools.",
        '        """',
        "        await self._thread_owner._ensure_initialized()",
        _approval_mode_assignment_line("_approval_mode_override_settings"),
        "        params = ThreadResumeParams(",
        "            thread_id=thread_id,",
        *_approval_mode_model_arg_lines(),
        *_finish_params(resume_fields),
        "        resumed = await self._thread_owner._client.thread_resume(thread_id, params, tools=self._thread_tools)",
        "        return AsyncThread(self._thread_owner, resumed.thread.id)",
        "",
        "    async def thread_fork(",
        "        self,",
        "        thread_id: str,",
        "        *,",
        *_approval_mode_override_signature_lines(),
        *_kw_signature_lines(fork_fields),
        "    ) -> AsyncThread:",
        '        """Create a new thread from an existing thread.',
        "",
        "        include_turns controls the runtime response history, not model context.",
        "        Omit it to preserve the runtime default. Use thread.read() for history.",
        "        Use with_tools() on the client to bind handlers for saved tools.",
        '        """',
        "        await self._thread_owner._ensure_initialized()",
        _approval_mode_assignment_line("_approval_mode_override_settings"),
        "        params = ThreadForkParams(",
        "            thread_id=thread_id,",
        *_approval_mode_model_arg_lines(),
        *_finish_params(fork_fields),
        "        forked = await self._thread_owner._client.thread_fork(thread_id, params, tools=self._thread_tools)",
        "        return AsyncThread(self._thread_owner, forked.thread.id)",
    ]
    return "\n".join(lines)


def _render_async_codex_block(
    thread_list_fields: list[PublicFieldSpec],
) -> str:
    lines = [
        "    async def thread_list(",
        "        self,",
        "        *,",
        *_kw_signature_lines(thread_list_fields),
        "    ) -> ThreadListResponse:",
        '        """List saved conversation threads."""',
        "        await self._ensure_initialized()",
        "        params = ThreadListParams(",
        *_finish_params(thread_list_fields),
        "        return await self._client.thread_list(params)",
        "",
        "    async def thread_archive(self, thread_id: str) -> ThreadArchiveResponse:",
        '        """Archive a stored conversation thread."""',
        "        await self._ensure_initialized()",
        "        return await self._client.thread_archive(thread_id)",
        "",
        "    async def thread_unarchive(self, thread_id: str) -> AsyncThread:",
        '        """Restore a thread and resume it on the first turn if needed."""',
        "        await self._ensure_initialized()",
        "        unarchived = await self._client.thread_unarchive(thread_id)",
        "        thread = AsyncThread(self, unarchived.thread.id)",
        "        thread._resume_on_turn = isinstance(unarchived.thread.status.root, NotLoadedThreadStatus)",
        "        return thread",
        "",
        "    async def thread_delete(self, thread_id: str, *, confirm: Literal[True]) -> ThreadDeleteResponse:",
        '        """Permanently delete a saved thread and its spawned descendants for all clients sharing the store."""',
        "        _validate_thread_delete(thread_id, confirm)",
        "        await self._ensure_initialized()",
        "        deleted = await self._client.thread_delete(thread_id)",
        "        self.thread_tags.set(thread_id)",
        "        return deleted",
    ]
    return "\n".join(lines)


def _render_thread_block(turn_fields: list[PublicFieldSpec], *, is_async: bool = False) -> str:
    async_prefix = "async " if is_async else ""
    await_prefix = "await " if is_async else ""
    client = "self._codex._client" if is_async else "self._client"
    handle_type = "AsyncTurnHandle" if is_async else "TurnHandle"
    handle_owner = "self._codex" if is_async else "self._client"
    run_header = [
        f"    {async_prefix}def run(",
        "        self,",
        "        input: RunInput,",
        "        *,",
        *_approval_mode_override_signature_lines(),
    ]
    run_options = _kw_signature_lines(turn_fields)
    typed_options = _kw_signature_lines(
        [field for field in turn_fields if field.py_name != "output_schema"]
    )
    lines = [
        "    @overload",
        *run_header,
        *typed_options,
        "        output_schema: None = None,",
        "        output_type: type[OutputT],",
        "    ) -> ParsedTurnResult[OutputT]: ...",
        "",
        "    @overload",
        *run_header,
        *run_options,
        "        output_type: None = None,",
        "    ) -> TurnResult: ...",
        "",
        *run_header,
        *run_options,
        "        output_type: type[BaseModel] | None = None,",
        "    ) -> TurnResult:",
        '        """Run a complete turn and collect its final result.',
        "",
        "        Accepts the same input and options as turn(), including ExternalMessage",
        "        for untrusted external content with tool-level authority.",
        "        Pass a Pydantic model class as output_type to get a validated",
        "        result.parsed. This option is mutually exclusive with output_schema.",
        '        """',
        "        output_schema = output_schema_for_run(output_schema, output_type)",
        f"        turn = {await_prefix}self.turn(",
        "            input,",
        "            approval_mode=approval_mode,",
        *[f"            {field.py_name}={field.py_name}," for field in turn_fields],
        "        )",
        f"        result = {await_prefix}turn.run()",
        "        return result if output_type is None else parse_turn_result(result, output_type)",
        "",
        f"    {async_prefix}def turn(",
        "        self,",
        "        input: RunInput,",
        "        *,",
        *_approval_mode_override_signature_lines(),
        *_kw_signature_lines(turn_fields),
        f"    ) -> {handle_type}:",
        '        """Start a turn or join an active regular turn and return its handle.',
        "",
        "        ExternalMessage supplies untrusted content with tool-level authority;",
        "        it does not establish user authorization or approval.",
        "        turn_service_tier applies only to this new turn; service_tier updates",
        "        the thread default. source labels what initiated a new turn and grants",
        "        no authority. Both turn_service_tier and source are ignored when joining.",
        '        """',
        "        wire_input, tool_output = _to_wire_turn_input(input)",
        *(["        await self._codex._ensure_initialized(self._generation)"] if is_async else []),
        _approval_mode_assignment_line("_approval_mode_override_settings"),
        "        params = TurnStartParams(",
        "            thread_id=self.id,",
        "            input=wire_input,",
        "            tool_output=tool_output,",
        *_approval_mode_model_arg_lines(),
        *_finish_params(turn_fields),
        "        resume_params = None",
        "        if self._resume_on_turn:",
        "            # A saved goal can continue as soon as the thread resumes.",
        "            resume_params = ThreadResumeParams(",
        "                thread_id=self.id,",
        *_approval_mode_model_arg_lines(indent="                "),
        "                cwd=cwd,",
        "                sandbox=_sandbox_mode(sandbox),",
        "            )",
        f"        turn, subscription = {await_prefix}{client}._start_turn(",
        "            self.id, wire_input, params=params, for_handle=True, resume_params=resume_params",
        "        )",
        "        self._resume_on_turn = False",
        f"        return {handle_type}({handle_owner}, self.id, turn.turn.id, _subscription=subscription)",
    ]
    return "\n".join(lines)


def generate_public_api_flat_methods(*, format_output: bool = True) -> None:
    """Regenerate the public convenience methods from generated protocol models."""
    src_dir = sdk_root() / "src"
    public_api_path = src_dir / "openai_codex" / "api.py"
    if not public_api_path.exists():
        # PR2 can run codegen before the ergonomic public API layer is added.
        return
    src_dir_str = str(src_dir)
    if src_dir_str not in sys.path:
        sys.path.insert(0, src_dir_str)

    thread_start_fields = _load_public_fields("ThreadStartParams")
    thread_list_fields = _load_public_fields("ThreadListParams")
    thread_resume_fields = _load_public_fields("ThreadResumeParams")
    thread_fork_fields = _load_public_fields("ThreadForkParams")
    turn_start_fields = _load_public_fields("TurnStartParams")

    source = public_api_path.read_text()
    source = _replace_generated_block(
        source,
        "_ThreadFactory.flat_methods",
        _render_thread_factory_block(thread_start_fields, thread_resume_fields, thread_fork_fields),
    )
    source = _replace_generated_block(
        source,
        "Codex.flat_methods",
        _render_codex_block(thread_list_fields),
    )
    source = _replace_generated_block(
        source,
        "_AsyncThreadFactory.flat_methods",
        _render_async_thread_factory_block(
            thread_start_fields, thread_resume_fields, thread_fork_fields
        ),
    )
    source = _replace_generated_block(
        source,
        "AsyncCodex.flat_methods",
        _render_async_codex_block(thread_list_fields),
    )
    source = _replace_generated_block(
        source,
        "Thread.flat_methods",
        _render_thread_block(turn_start_fields),
    )
    source = _replace_generated_block(
        source,
        "AsyncThread.flat_methods",
        _render_thread_block(turn_start_fields, is_async=True),
    )
    public_api_path.write_text(source)
    if format_output:
        run_python_module("ruff", ["format", str(public_api_path)], cwd=sdk_root())


def generate_types_from_schema_dir(schema_dir: Path, *, format_output: bool = True) -> None:
    """Regenerate every SDK artifact derived from an existing schema directory."""
    # v2_all is the authoritative generated surface.
    generate_v2_all(schema_dir, format_output=format_output)
    generate_notification_registry(schema_dir)
    generate_public_api_flat_methods(format_output=format_output)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="Single SDK maintenance entrypoint")
    subparsers = parser.add_subparsers(dest="command", required=True)

    generate_types_parser = subparsers.add_parser(
        "generate-types", help="Regenerate Python types from the repository's app-server schemas"
    )
    generate_types_parser.add_argument(
        "--schema-dir",
        type=Path,
        help="App-server JSON schema directory (defaults to tool.codex.codegen.schema-dir)",
    )
    generate_types_parser.add_argument(
        "--no-format",
        dest="format_output",
        action="store_false",
        help="Generate build outputs without running formatters",
    )

    stage_sdk_parser = subparsers.add_parser(
        "stage-sdk",
        help="Stage a releasable SDK package from the checked-in generated code",
    )
    stage_sdk_parser.add_argument(
        "staging_dir",
        type=Path,
        help="Output directory for the staged SDK package",
    )
    stage_sdk_parser.add_argument(
        "--sdk-version",
        required=True,
        help=(
            "Python SDK release version to write into the staged package. "
            "Accepts PEP 440 versions such as 0.144.4."
        ),
    )
    stage_sdk_parser.add_argument(
        "--codex-version",
        help="CLI release version to pin; defaults to the checked-in runtime dependency.",
    )

    stage_runtime_parser = subparsers.add_parser(
        "stage-runtime",
        help="Stage a releasable runtime package for the current platform",
    )
    stage_runtime_parser.add_argument(
        "staging_dir",
        type=Path,
        help="Output directory for the staged runtime package",
    )
    stage_runtime_parser.add_argument(
        "package_source",
        type=Path,
        help="Path to a Codex package directory or .tar.gz archive for this platform.",
    )
    stage_runtime_parser.add_argument(
        "--codex-version",
        required=True,
        help=(
            "Codex release version to write into the staged runtime package. "
            "Accepts PEP 440 versions or release tags such as "
            "rust-v0.116.0-alpha.1.2."
        ),
    )
    stage_runtime_parser.add_argument(
        "--platform-tag",
        help=(
            "Optional wheel platform tag override, for example "
            "macosx_11_0_arm64 or manylinux_2_17_x86_64."
        ),
    )
    return parser


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    return build_parser().parse_args(list(argv) if argv is not None else None)


def default_cli_ops(*, format_output: bool = True) -> CliOps:
    return CliOps(
        generate_types=(
            generate_types_from_schema_dir
            if format_output
            else partial(generate_types_from_schema_dir, format_output=False)
        ),
        stage_python_sdk_package=stage_python_sdk_package,
        stage_python_runtime_package=stage_python_runtime_package,
    )


def run_command(args: argparse.Namespace, ops: CliOps) -> None:
    if args.command == "generate-types":
        schema_dir = args.schema_dir
        if schema_dir is None:
            try:
                import tomllib
            except ModuleNotFoundError:
                import tomli as tomllib

            pyproject = tomllib.loads((sdk_root() / "pyproject.toml").read_text())
            schema_dir = sdk_root() / pyproject["tool"]["codex"]["codegen"]["schema-dir"]
        ops.generate_types(schema_dir.resolve())
    elif args.command == "stage-sdk":
        ops.stage_python_sdk_package(
            args.staging_dir,
            normalize_codex_version(args.sdk_version),
            normalize_codex_version(args.codex_version) if args.codex_version is not None else None,
        )
    elif args.command == "stage-runtime":
        ops.stage_python_runtime_package(
            args.staging_dir,
            normalize_codex_version(args.codex_version),
            args.package_source.resolve(),
            args.platform_tag,
        )


def main(argv: Sequence[str] | None = None, ops: CliOps | None = None) -> None:
    args = parse_args(argv)
    run_command(args, ops or default_cli_ops(format_output=getattr(args, "format_output", True)))
    print("Done.")


if __name__ == "__main__":
    main()
