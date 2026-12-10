# UI extensions versioning

The UI tree renderer owns one integer version across extension points. Each
client reports the version it can render. For example, statusline providers
receive it in `app.ui_extensions_version`. The first GA version is 1.

The [manifest](ui-extensions-versioning.json) records the current version and
the first version that supports each element, property, and named string value.
A provider can use a feature when its entry is at or below the client version.
Use the types for valid combinations. The manifest does not describe numeric
limits, free-form strings, or layout behavior.

## Updating the rendering contract

1. Increment `UI_EXTENSIONS_VERSION` in [ui_tree.rs](../ui_tree.rs) once per
   PR that adds capabilities. A version can also introduce new combinations
   of existing properties without adding names. Keep earlier inputs working.
2. Update the UI tree types and run `just write-ui-extensions-versioning`
   from the repository root. Commit the generated files. The generator reads
   the renderer version and TypeScript `Element` union exported by Rust.
   The current manifest supplies the first versions of existing entries.
3. If another PR changes the manifest first, take the target branch's manifest
   as the starting point, bump the renderer version again and regenerate.
   Git treats concurrent edits to the renderer manifest as a conflict.
   To regenerate against the target after fetching it, use e.g.
   `UI_EXTENSIONS_BASE=origin/main just write-ui-extensions-versioning`.

CI compares the proposed manifest with the merge target. Existing names must
remain at their original versions. Every addition gets the new renderer
version. CI also checks the bundled copy and TypeScript reference. Changes
to valid combinations and rendering behavior need separate tests.

Versions advance independently of CLI releases. No release snapshot is needed.
