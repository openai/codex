use std::collections::HashMap;
use std::collections::HashSet;
use std::io::ErrorKind;
use std::sync::LazyLock;

use codex_exec_server::ExecutorFileSystem;
use codex_exec_server::FileSystemSandboxContext;
use codex_exec_server::GetMetadataOptions;
use codex_shell_command::bash::parse_literal_shell_word;
use tree_sitter::Parser;
use tree_sitter::Query;
use tree_sitter::QueryCursor;
use tree_sitter::StreamingIterator;
use tree_sitter_bash::LANGUAGE as BASH;

use crate::ApplyPatchAction;
use crate::ApplyPatchArgs;
use crate::ApplyPatchError;
use crate::ApplyPatchFileChange;
use crate::ApplyPatchFileUpdate;
use crate::IoError;
use crate::MaybeApplyPatchVerified;
use crate::parser::Hunk;
use crate::parser::ParseError;
use crate::parser::parse_patch;
use crate::unified_diff_from_chunks;
use codex_utils_path_uri::PathConvention;
use codex_utils_path_uri::PathUri;
use tree_sitter::LanguageError;

const APPLY_PATCH_COMMANDS: [&str; 2] = ["apply_patch", "applypatch"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApplyPatchShell {
    Unix,
    PowerShell,
    Cmd,
}

#[derive(Debug, PartialEq)]
pub enum MaybeApplyPatch {
    Body {
        args: ApplyPatchArgs,
        workdir: Option<String>,
    },
    ImplicitInvocation,
    ShellParseError(ExtractHeredocError),
    PatchParseError(ParseError),
    NotApplyPatch,
}

#[derive(Debug, PartialEq)]
pub enum ExtractHeredocError {
    CommandDidNotStartWithApplyPatch,
    UnsupportedInvocation,
    FailedToLoadBashGrammar(LanguageError),
    FailedToParsePatchIntoAst,
    FailedToFindHeredocBody,
}

fn classify_shell_name(shell: &str, convention: PathConvention) -> Option<String> {
    let basename = convention.path_segments(shell).next_back()?;
    let stem = basename
        .rsplit_once('.')
        .and_then(|(stem, _extension)| (!stem.is_empty()).then_some(stem))
        .unwrap_or(basename);
    Some(stem.to_ascii_lowercase())
}

fn classify_shell(shell: &str, flag: &str, convention: PathConvention) -> Option<ApplyPatchShell> {
    classify_shell_name(shell, convention).and_then(|name| match name.as_str() {
        "bash" | "zsh" | "sh" if matches!(flag, "-lc" | "-c") => Some(ApplyPatchShell::Unix),
        "pwsh" | "powershell" if flag.eq_ignore_ascii_case("-command") => {
            Some(ApplyPatchShell::PowerShell)
        }
        "cmd" if flag.eq_ignore_ascii_case("/c") => Some(ApplyPatchShell::Cmd),
        _ => None,
    })
}

fn can_skip_flag(shell: &str, flag: &str, convention: PathConvention) -> bool {
    classify_shell_name(shell, convention).is_some_and(|name| {
        matches!(name.as_str(), "pwsh" | "powershell") && flag.eq_ignore_ascii_case("-noprofile")
    })
}

fn parse_shell_script<'a>(argv: &'a [String], cwd: &PathUri) -> Option<(ApplyPatchShell, &'a str)> {
    let convention = cwd.infer_path_convention()?;
    match argv {
        [shell, flag, script] => classify_shell(shell, flag, convention).map(|shell_type| {
            let script = script.as_str();
            (shell_type, script)
        }),
        [shell, skip_flag, flag, script] => {
            if !can_skip_flag(shell, skip_flag, convention) {
                return None;
            }
            classify_shell(shell, flag, convention).map(|shell_type| {
                let script = script.as_str();
                (shell_type, script)
            })
        }
        _ => None,
    }
}

/// `cwd` supplies the path convention used to interpret the shell executable in `argv`.
pub fn maybe_parse_apply_patch(argv: &[String], cwd: &PathUri) -> MaybeApplyPatch {
    let (body, workdir) = match argv {
        [body] if parse_patch(body).is_ok() => return MaybeApplyPatch::ImplicitInvocation,
        [cmd, body] if APPLY_PATCH_COMMANDS.contains(&cmd.as_str()) => (body.as_str(), None),
        _ => {
            let Some((shell, script)) = parse_shell_script(argv, cwd) else {
                return MaybeApplyPatch::NotApplyPatch;
            };
            if parse_patch(script).is_ok() {
                return MaybeApplyPatch::ImplicitInvocation;
            }
            match extract_apply_patch_from_shell(shell, script) {
                Ok(patch) => patch,
                Err(ExtractHeredocError::CommandDidNotStartWithApplyPatch) => {
                    return MaybeApplyPatch::NotApplyPatch;
                }
                Err(ExtractHeredocError::UnsupportedInvocation) => {
                    return MaybeApplyPatch::PatchParseError(ParseError::InvalidPatchError(
                        "Unsupported apply_patch invocation.".to_owned(),
                    ));
                }
                Err(e) => return MaybeApplyPatch::ShellParseError(e),
            }
        }
    };
    match parse_patch(body) {
        Ok(args) => MaybeApplyPatch::Body { args, workdir },
        Err(e) => MaybeApplyPatch::PatchParseError(e),
    }
}

/// `cwd` must identify an absolute environment-native path so relative patch paths can be
/// resolved without projecting them onto the app-server or exec-server host.
pub async fn maybe_parse_apply_patch_verified(
    argv: &[String],
    cwd: &PathUri,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&FileSystemSandboxContext>,
) -> MaybeApplyPatchVerified {
    match maybe_parse_apply_patch(argv, cwd) {
        MaybeApplyPatch::Body { args, workdir } => {
            let result = async {
                let (cwd, physical_cwd) =
                    checked_patch_cwd(cwd, workdir.as_deref(), fs, sandbox).await?;
                args.check_patch_parents(&cwd, &physical_cwd, fs, sandbox)
                    .await?;
                verify_apply_patch_args(args, &cwd, fs, sandbox).await
            }
            .await;
            match result {
                Ok(action) => MaybeApplyPatchVerified::Body(action),
                Err(err) => MaybeApplyPatchVerified::CorrectnessError(err),
            }
        }
        MaybeApplyPatch::ImplicitInvocation => {
            MaybeApplyPatchVerified::CorrectnessError(ApplyPatchError::ImplicitInvocation)
        }
        MaybeApplyPatch::ShellParseError(e) => MaybeApplyPatchVerified::ShellParseError(e),
        MaybeApplyPatch::PatchParseError(e) => MaybeApplyPatchVerified::CorrectnessError(e.into()),
        MaybeApplyPatch::NotApplyPatch => MaybeApplyPatchVerified::NotApplyPatch,
    }
}

/// Verify file changes in the selected patch directory.
pub async fn verify_apply_patch_args(
    args: ApplyPatchArgs,
    cwd: &PathUri,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&FileSystemSandboxContext>,
) -> Result<ApplyPatchAction, ApplyPatchError> {
    let ApplyPatchArgs { patch, hunks, .. } = args;
    let mut changes = HashMap::new();
    for hunk in hunks {
        let path = hunk.resolve_path(cwd)?;
        if changes.contains_key(&path) {
            return Err(ParseError::InvalidPatchError(format!(
                "multiple operations target {}",
                path.inferred_native_path_string()
            ))
            .into());
        }
        match hunk {
            Hunk::AddFile { contents, .. } => {
                changes.insert(path, ApplyPatchFileChange::Add { content: contents });
            }
            Hunk::DeleteFile { .. } => {
                let content = fs
                    .read_file_text(&path, Default::default(), sandbox)
                    .await
                    .map_err(|source| {
                        ApplyPatchError::IoError(IoError {
                            context: format!(
                                "Failed to read {}",
                                path.inferred_native_path_string()
                            ),
                            source,
                        })
                    })?;
                changes.insert(path, ApplyPatchFileChange::Delete { content });
            }
            Hunk::UpdateFile {
                move_path, chunks, ..
            } => {
                let ApplyPatchFileUpdate {
                    unified_diff,
                    content: contents,
                    ..
                } = unified_diff_from_chunks(&path, &chunks, fs, sandbox).await?;
                changes.insert(
                    path,
                    ApplyPatchFileChange::Update {
                        unified_diff,
                        move_path: move_path
                            .map(|path| cwd.join(&path.to_string_lossy()))
                            .transpose()?,
                        new_content: contents,
                    },
                );
            }
        }
    }
    Ok(ApplyPatchAction {
        changes,
        patch,
        cwd: cwd.clone(),
    })
}

/// Check the shell's starting directory and inline cd before running hooks.
/// Keep the requested path for hooks, permissions and edits. Only use the
/// physical directory to check whether `..` changes the target.
pub async fn checked_patch_cwd(
    cwd: &PathUri,
    workdir: Option<&str>,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&FileSystemSandboxContext>,
) -> Result<(PathUri, PathUri), ApplyPatchError> {
    let start = checked_directory(cwd.clone(), fs, sandbox).await?;
    let Some(cd) = workdir else {
        return Ok(start);
    };
    // A lexical join would silently discard the missing directory in missing/../src.
    for dir in parent_steps(cwd, cd)? {
        let (dir, physical) = checked_directory(dir, fs, sandbox).await?;
        checked_parent(&dir, &physical, fs, sandbox).await?;
    }
    checked_directory(cwd.join(cd)?, fs, sandbox).await
}

impl ApplyPatchArgs {
    /// Check the final paths after hook rewrites, including both ends of a move.
    pub async fn check_patch_parents(
        &self,
        cwd: &PathUri,
        physical_cwd: &PathUri,
        fs: &dyn ExecutorFileSystem,
        sandbox: Option<&FileSystemSandboxContext>,
    ) -> Result<(), ApplyPatchError> {
        if cwd == physical_cwd {
            return Ok(());
        }
        let mut parents = HashSet::new();
        for hunk in &self.hunks {
            let (source, destination) = hunk.paths();
            for path in std::iter::once(source).chain(destination) {
                let path = path.to_string_lossy();
                if path.contains("..") && cwd.join(&path)? != physical_cwd.join(&path)? {
                    parents.extend(parent_steps(cwd, &path)?);
                }
            }
        }

        // Only `..` steps out of the working directory or its ancestors can
        // disagree. Walk those parents once, even if many files use the same path.
        let (mut dir, mut physical) = (cwd.clone(), physical_cwd.clone());
        while dir != physical && parents.remove(&dir) {
            (dir, physical) = checked_parent(&dir, &physical, fs, sandbox).await?;
        }
        Ok(())
    }
}

// Keep the trailing slash when sending a Windows drive root to the executor.
// Otherwise file:///C: becomes the drive-relative path C: on Windows.
fn directory_uri(path: PathUri) -> Result<PathUri, ApplyPatchError> {
    // Use the same spelling for dir/, dir/. and dir when comparing parents.
    let path = path.join(".")?;
    if matches!(path.decoded_path_bytes().as_ref(), [b'/', drive, b':'] if drive.is_ascii_alphabetic())
    {
        return Ok(PathUri::parse(&format!("{path}/"))?);
    }
    Ok(path)
}

// Return the directories that a lexical join would erase at each `..`.
// On Windows the first component can start immediately after a drive prefix.
fn parent_steps(cwd: &PathUri, path: &str) -> Result<Vec<PathUri>, ApplyPatchError> {
    let separators: &[char] = match cwd.infer_path_convention() {
        Some(PathConvention::Windows) => &['/', '\\', ':'],
        _ => &['/'],
    };
    let mut dirs = Vec::new();
    let mut offset = 0;
    for part in path.split_inclusive(separators) {
        if part.trim_end_matches(separators) == ".." {
            dirs.push(directory_uri(cwd.join(&path[..offset])?)?);
        }
        offset += part.len();
    }
    Ok(dirs)
}

async fn checked_parent(
    dir: &PathUri,
    physical: &PathUri,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&FileSystemSandboxContext>,
) -> Result<(PathUri, PathUri), ApplyPatchError> {
    let parent = directory_uri(dir.join("..")?)?;
    let physical_parent = directory_uri(physical.join("..")?)?;
    if dir != physical
        && directory_uri(fs.canonicalize(&parent, sandbox).await?)? != physical_parent
    {
        return Err(ParseError::InvalidPatchError(format!(
            "Ambiguous parent of {}. Retry with an absolute path.",
            dir.inferred_native_path_string()
        ))
        .into());
    }
    Ok((parent, physical_parent))
}

async fn checked_directory(
    path: PathUri,
    fs: &dyn ExecutorFileSystem,
    sandbox: Option<&FileSystemSandboxContext>,
) -> Result<(PathUri, PathUri), ApplyPatchError> {
    let path = directory_uri(path)?;
    let cd_error = |source| IoError {
        context: format!(
            "Cannot change directory to {}",
            path.inferred_native_path_string()
        ),
        source,
    };
    let resolved = directory_uri(fs.canonicalize(&path, sandbox).await.map_err(cd_error)?)?;
    if resolved.infer_path_convention() == Some(PathConvention::Posix) {
        // Looking up a child checks both that this is a directory and that we can
        // search it. The child need not exist. Never create it or follow a link.
        let child = resolved.join(".codex-cd-check")?;
        let options = GetMetadataOptions {
            follow_symlinks: false,
        };
        if let Err(err) = fs.get_metadata(&child, options, sandbox).await
            && err.kind() != ErrorKind::NotFound
        {
            return Err(cd_error(err).into());
        }
    } else if !fs
        .get_metadata(&resolved, Default::default(), sandbox)
        .await
        .map_err(cd_error)?
        .is_directory
    {
        return Err(cd_error(ErrorKind::NotADirectory.into()).into());
    }
    Ok((path, resolved))
}

/// Recognize a standalone apply_patch heredoc, optionally preceded by a single
/// `cd <path> &&`. The outer anchors exclude unrelated commands. Reject unsafe
/// arguments after matching so they cannot fall through and skip patch hooks.
fn extract_apply_patch_from_shell(
    shell: ApplyPatchShell,
    src: &str,
) -> Result<(&str, Option<String>), ExtractHeredocError> {
    static APPLY_PATCH_QUERY: LazyLock<Query> = LazyLock::new(|| {
        let language = BASH.into();
        #[expect(clippy::expect_used)]
        Query::new(
            &language,
            r#"
            (program
              . (redirected_statement
                  body: [
                    (command name: (command_name (word)) @apply_name .) @apply
                    (list
                      . (command name: (command_name (word)) @cd_name .
                                 argument: (_) @cd_path .)
                      "&&"
                      . (command name: (command_name (word)) @apply_name) @apply .)
                  ]
                  redirect: (heredoc_redirect
                              . (heredoc_start)
                              . (heredoc_body) @heredoc
                              . (heredoc_end) .)
                  (#eq? @cd_name "cd")
                  (#any-of? @apply_name "apply_patch" "applypatch")) @statement
              .)
            "#,
        )
        .expect("valid bash query")
    });

    let lang = BASH.into();
    let mut parser = Parser::new();
    parser
        .set_language(&lang)
        .map_err(ExtractHeredocError::FailedToLoadBashGrammar)?;
    let tree = parser
        .parse(src, None)
        .ok_or(ExtractHeredocError::FailedToParsePatchIntoAst)?;

    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(&APPLY_PATCH_QUERY, tree.root_node(), src.as_bytes());
    let Some(m) = matches.next() else {
        return Err(ExtractHeredocError::CommandDidNotStartWithApplyPatch);
    };

    if tree.root_node().has_error() {
        return Err(ExtractHeredocError::UnsupportedInvocation);
    }

    let mut heredoc = None;
    let mut cd_path = None;
    for capture in m.captures {
        let node = capture.node;
        let text = &src[node.byte_range()];
        match APPLY_PATCH_QUERY.capture_names()[capture.index as usize] {
            "heredoc" => heredoc = Some(text.trim_end_matches('\n')),
            "statement" if node.named_child_count() != 2 => {
                return Err(ExtractHeredocError::UnsupportedInvocation);
            }
            "cd_name" if node.prev_named_sibling().is_some() => {
                return Err(ExtractHeredocError::UnsupportedInvocation);
            }
            // Keep assignments like LANG=C, but a redirect can fail before the patch runs.
            "apply"
                if node.child_by_field_name("redirect").is_some()
                    || node.child_by_field_name("argument").is_some() =>
            {
                return Err(ExtractHeredocError::UnsupportedInvocation);
            }
            "cd_path" => {
                let dir = match node.kind() {
                    // Windows paths keep their backslashes, including the UNC prefix.
                    "word" if shell != ApplyPatchShell::Unix => text
                        .chars()
                        .all(|c| c.is_alphanumeric() || r"/\._-:@+".contains(c))
                        .then(|| text.to_owned()),
                    "string" if shell != ApplyPatchShell::Unix => text
                        .strip_prefix('"')
                        .and_then(|s| s.strip_suffix('"'))
                        .filter(|s| !s.contains(['"', '$', '`', '%', '!', '*', '?', '[', ']']))
                        .map(str::to_owned),
                    // A concatenation can omit punctuation, e.g. the '$' in src$.
                    "word" | "string" | "raw_string" => parse_literal_shell_word(node, src),
                    _ => None,
                }
                // PathUri::join strips tabs and line breaks, which can select a different directory.
                .filter(|dir| {
                    !dir.is_empty() && !dir.starts_with('-') && !dir.contains(['\t', '\n', '\r'])
                })
                .ok_or(ExtractHeredocError::UnsupportedInvocation)?;
                cd_path = Some(dir);
            }
            _ => {}
        }
    }
    Ok((
        heredoc.ok_or(ExtractHeredocError::FailedToFindHeredocBody)?,
        cd_path,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use assert_matches::assert_matches;
    use codex_exec_server::LOCAL_FS;
    use pretty_assertions::assert_eq;
    use std::fs;
    use std::path::PathBuf;
    use std::string::ToString;
    use tempfile::tempdir;

    /// Helper to construct a patch with the given body.
    fn wrap_patch(body: &str) -> String {
        format!("*** Begin Patch\n{body}\n*** End Patch")
    }

    fn strs_to_strings(strs: &[&str]) -> Vec<String> {
        strs.iter().map(ToString::to_string).collect()
    }

    // Test helpers to reduce repetition when building bash -lc heredoc scripts
    fn args_bash(script: &str) -> Vec<String> {
        strs_to_strings(&["bash", "-lc", script])
    }

    fn args_powershell(script: &str) -> Vec<String> {
        strs_to_strings(&["powershell.exe", "-Command", script])
    }

    fn args_powershell_no_profile(script: &str) -> Vec<String> {
        strs_to_strings(&["powershell.exe", "-NoProfile", "-Command", script])
    }

    fn args_pwsh(script: &str) -> Vec<String> {
        strs_to_strings(&["pwsh", "-NoProfile", "-Command", script])
    }

    fn args_cmd(script: &str) -> Vec<String> {
        strs_to_strings(&["cmd.exe", "/c", script])
    }

    fn heredoc_script(prefix: &str) -> String {
        format!(
            "{prefix}apply_patch <<'PATCH'\n*** Begin Patch\n*** Add File: foo\n+hi\n*** End Patch\nPATCH"
        )
    }

    fn heredoc_script_ps(prefix: &str, suffix: &str) -> String {
        format!(
            "{prefix}apply_patch <<'PATCH'\n*** Begin Patch\n*** Add File: foo\n+hi\n*** End Patch\nPATCH{suffix}"
        )
    }

    fn expected_single_add() -> Vec<Hunk> {
        vec![Hunk::AddFile {
            path: PathBuf::from("foo"),
            contents: "hi\n".to_string(),
        }]
    }

    #[track_caller]
    fn assert_match_args(args: Vec<String>, expected_workdir: Option<&str>) {
        assert_match_args_with_cwd(
            args,
            &PathUri::parse("file:///workspace").expect("valid POSIX test cwd"),
            expected_workdir,
        );
    }

    #[track_caller]
    fn assert_match_args_with_cwd(
        args: Vec<String>,
        cwd: &PathUri,
        expected_workdir: Option<&str>,
    ) {
        match maybe_parse_apply_patch(&args, cwd) {
            MaybeApplyPatch::Body { args, workdir } => {
                assert_eq!(workdir.as_deref(), expected_workdir);
                assert_eq!(args.hunks, expected_single_add());
            }
            result => panic!("expected MaybeApplyPatch::Body got {result:?}"),
        }
    }

    #[track_caller]
    fn assert_match(script: &str, expected_workdir: Option<&str>) {
        let args = args_bash(script);
        assert_match_args(args, expected_workdir);
    }

    fn assert_not_match(script: &str) {
        let args = args_bash(script);
        assert_matches!(
            maybe_parse_apply_patch(
                &args,
                &PathUri::parse("file:///workspace").expect("valid POSIX test cwd"),
            ),
            MaybeApplyPatch::NotApplyPatch
        );
    }

    #[tokio::test]
    async fn test_implicit_patch_single_arg_is_error() {
        let patch = "*** Begin Patch\n*** Add File: foo\n+hi\n*** End Patch".to_string();
        let args = vec![patch];
        let dir = tempdir().unwrap();
        assert_matches!(
            maybe_parse_apply_patch(
                &args,
                &PathUri::from_host_native_path(dir.path()).expect("absolute test path"),
            ),
            MaybeApplyPatch::ImplicitInvocation
        );
        assert_matches!(
            maybe_parse_apply_patch_verified(
                &args,
                &PathUri::from_host_native_path(dir.path()).expect("absolute test path"),
                LOCAL_FS.as_ref(),
                /*sandbox*/ None,
            )
            .await,
            MaybeApplyPatchVerified::CorrectnessError(ApplyPatchError::ImplicitInvocation)
        );
    }

    #[tokio::test]
    async fn test_implicit_patch_bash_script_is_error() {
        let script = "*** Begin Patch\n*** Add File: foo\n+hi\n*** End Patch";
        let args = args_bash(script);
        let dir = tempdir().unwrap();
        assert_matches!(
            maybe_parse_apply_patch(
                &args,
                &PathUri::from_host_native_path(dir.path()).expect("absolute test path"),
            ),
            MaybeApplyPatch::ImplicitInvocation
        );
        assert_matches!(
            maybe_parse_apply_patch_verified(
                &args,
                &PathUri::from_host_native_path(dir.path()).expect("absolute test path"),
                LOCAL_FS.as_ref(),
                /*sandbox*/ None,
            )
            .await,
            MaybeApplyPatchVerified::CorrectnessError(ApplyPatchError::ImplicitInvocation)
        );
    }

    #[tokio::test]
    async fn test_literal() {
        let args = strs_to_strings(&[
            "apply_patch",
            r#"*** Begin Patch
*** Add File: foo
+hi
*** End Patch
"#,
        ]);

        match maybe_parse_apply_patch(
            &args,
            &PathUri::parse("file:///workspace").expect("valid POSIX test cwd"),
        ) {
            MaybeApplyPatch::Body { args, .. } => {
                assert_eq!(
                    args.hunks,
                    vec![Hunk::AddFile {
                        path: PathBuf::from("foo"),
                        contents: "hi\n".to_string()
                    }]
                );
            }
            result => panic!("expected MaybeApplyPatch::Body got {result:?}"),
        }
    }

    #[tokio::test]
    async fn test_literal_applypatch() {
        let args = strs_to_strings(&[
            "applypatch",
            r#"*** Begin Patch
*** Add File: foo
+hi
*** End Patch
"#,
        ]);

        match maybe_parse_apply_patch(
            &args,
            &PathUri::parse("file:///workspace").expect("valid POSIX test cwd"),
        ) {
            MaybeApplyPatch::Body { args, .. } => {
                assert_eq!(
                    args.hunks,
                    vec![Hunk::AddFile {
                        path: PathBuf::from("foo"),
                        contents: "hi\n".to_string()
                    }]
                );
            }
            result => panic!("expected MaybeApplyPatch::Body got {result:?}"),
        }
    }

    #[tokio::test]
    async fn test_heredoc() {
        assert_match(&heredoc_script(""), /*expected_workdir*/ None);
    }

    #[tokio::test]
    async fn test_heredoc_non_login_shell() {
        let script = heredoc_script("");
        let args = strs_to_strings(&["bash", "-c", &script]);
        assert_match_args(args, /*expected_workdir*/ None);
    }

    #[tokio::test]
    async fn test_heredoc_applypatch() {
        let args = strs_to_strings(&[
            "bash",
            "-lc",
            r#"applypatch <<'PATCH'
*** Begin Patch
*** Add File: foo
+hi
*** End Patch
PATCH"#,
        ]);

        match maybe_parse_apply_patch(
            &args,
            &PathUri::parse("file:///workspace").expect("valid POSIX test cwd"),
        ) {
            MaybeApplyPatch::Body { args, workdir } => {
                assert_eq!(workdir, None);
                assert_eq!(
                    args.hunks,
                    vec![Hunk::AddFile {
                        path: PathBuf::from("foo"),
                        contents: "hi\n".to_string()
                    }]
                );
            }
            result => panic!("expected MaybeApplyPatch::Body got {result:?}"),
        }
    }

    #[tokio::test]
    async fn test_powershell_heredoc() {
        let script = heredoc_script("");
        assert_match_args(args_powershell(&script), /*expected_workdir*/ None);
    }
    #[tokio::test]
    async fn test_powershell_heredoc_no_profile() {
        let script = heredoc_script("");
        assert_match_args(
            args_powershell_no_profile(&script),
            /*expected_workdir*/ None,
        );
    }
    #[tokio::test]
    async fn test_pwsh_heredoc() {
        let script = heredoc_script("");
        assert_match_args(args_pwsh(&script), /*expected_workdir*/ None);
    }

    #[tokio::test]
    async fn test_apply_patch_interception_uses_cwd_convention_for_windows_pwsh_path() {
        assert_match_args(args_pwsh(&heredoc_script(r"cd .\src && ")), Some(r".\src"));
        let script = heredoc_script(r#"cd "\\server\shared folder" && "#);
        assert_match_args_with_cwd(
            strs_to_strings(&[
                r"C:\Program Files\PowerShell\7\pwsh.exe",
                "-NoProfile",
                "-Command",
                &script,
            ]),
            &PathUri::parse("file:///C:/windows").expect("valid Windows test cwd"),
            Some(r"\\server\shared folder"),
        );
    }

    #[tokio::test]
    async fn test_cmd_heredoc_with_cd() {
        let script = heredoc_script("cd foo && ");
        assert_match_args(args_cmd(&script), Some("foo"));
    }

    #[tokio::test]
    async fn test_heredoc_with_leading_cd() {
        assert_match(&heredoc_script("cd foo && "), Some("foo"));
    }

    #[tokio::test]
    async fn test_cd_with_semicolon_is_ignored() {
        assert_not_match(&heredoc_script("cd foo; "));
    }

    #[tokio::test]
    async fn test_cd_or_apply_patch_is_ignored() {
        assert_not_match(&heredoc_script("cd bar || "));
    }

    #[tokio::test]
    async fn test_cd_pipe_apply_patch_is_ignored() {
        assert_not_match(&heredoc_script("cd bar | "));
    }

    #[tokio::test]
    async fn test_cd_single_quoted_path_with_spaces() {
        assert_match(&heredoc_script("cd 'foo bar' && "), Some("foo bar"));
    }

    #[tokio::test]
    async fn test_cd_path_must_be_literal() {
        assert_match(&heredoc_script("cd \"foo bar\" && "), Some("foo bar"));
        assert_match(&heredoc_script("cd \"src$\" && "), Some("src$"));
        let cwd = PathUri::parse("file:///workspace").unwrap();
        for prefix in [
            r#"cd "packages/$PACKAGE" && "#,
            "cd ~/repo && ",
            "cd src$ && ",
            "CDPATH=nested cd src && ",
        ] {
            assert_matches!(
                maybe_parse_apply_patch(&args_bash(&heredoc_script(prefix)), &cwd),
                MaybeApplyPatch::PatchParseError(_)
            );
        }
    }

    #[tokio::test]
    async fn test_echo_and_apply_patch_is_ignored() {
        assert_not_match(&heredoc_script("echo foo && "));
    }

    #[tokio::test]
    async fn test_apply_patch_with_arg_is_ignored() {
        let script = "apply_patch foo <<'PATCH'\n*** Begin Patch\n*** Add File: foo\n+hi\n*** End Patch\nPATCH";
        assert_not_match(script);
    }

    #[tokio::test]
    async fn test_double_cd_then_apply_patch_is_ignored() {
        assert_not_match(&heredoc_script("cd foo && cd bar && "));
    }

    #[tokio::test]
    async fn test_cd_two_args_is_ignored() {
        assert_not_match(&heredoc_script("cd foo bar && "));
    }

    #[tokio::test]
    async fn test_cd_then_apply_patch_then_extra_is_ignored() {
        let script = heredoc_script_ps("cd bar && ", " && echo done");
        assert_not_match(&script);
    }

    #[tokio::test]
    async fn test_echo_then_cd_and_apply_patch_is_ignored() {
        // Ensure preceding commands before the `cd && apply_patch <<...` sequence do not match.
        assert_not_match(&heredoc_script("echo foo; cd bar && "));
    }

    #[tokio::test]
    async fn test_apply_patch_should_resolve_absolute_paths_in_cwd() {
        let session_dir = tempdir().unwrap();
        let relative_path = "source.txt";

        // Note that we need this file to exist for the patch to be "verified"
        // and parsed correctly.
        let session_file_path = session_dir.path().join(relative_path);
        fs::write(&session_file_path, "session directory content\n").unwrap();

        let argv = vec![
            "apply_patch".to_string(),
            r#"*** Begin Patch
*** Update File: source.txt
@@
-session directory content
+updated session directory content
*** End Patch"#
                .to_string(),
        ];

        let result = maybe_parse_apply_patch_verified(
            &argv,
            &PathUri::from_host_native_path(session_dir.path()).expect("absolute test path"),
            LOCAL_FS.as_ref(),
            /*sandbox*/ None,
        )
        .await;

        // Verify the patch contents - as otherwise we may have pulled contents
        // from the wrong file (as we're using relative paths)
        assert_eq!(
            result,
            MaybeApplyPatchVerified::Body(ApplyPatchAction {
                changes: HashMap::from([(
                    PathUri::from_host_native_path(session_dir.path().join(relative_path))
                        .expect("absolute test path"),
                    ApplyPatchFileChange::Update {
                        unified_diff: r#"@@ -1 +1 @@
-session directory content
+updated session directory content
"#
                        .to_string(),
                        move_path: None,
                        new_content: "updated session directory content\n".to_string(),
                    },
                )]),
                patch: argv[1].clone(),
                cwd: PathUri::from_host_native_path(session_dir.path())
                    .expect("absolute test path"),
            })
        );
    }

    #[tokio::test]
    async fn test_apply_patch_resolves_move_path_with_effective_cwd() {
        let session_dir = tempdir().unwrap();
        let worktree_rel = "nested/alt";
        let worktree_dir = session_dir.path().join(worktree_rel);
        fs::create_dir_all(&worktree_dir).unwrap();

        let source_name = "old.txt";
        let dest_name = "renamed.txt";
        let source_path = worktree_dir.join(source_name);
        fs::write(&source_path, "before\n").unwrap();

        let patch = wrap_patch(&format!(
            r#"*** Update File: {source_name}
*** Move to: {dest_name}
@@
-before
+after"#
        ));

        let shell_script = format!("cd {worktree_rel} && apply_patch <<'PATCH'\n{patch}\nPATCH");
        let cwd = PathUri::from_host_native_path(session_dir.path()).unwrap();
        let result = maybe_parse_apply_patch_verified(
            &args_bash(&shell_script),
            &cwd,
            LOCAL_FS.as_ref(),
            /*sandbox*/ None,
        )
        .await;
        let action = match result {
            MaybeApplyPatchVerified::Body(action) => action,
            other => panic!("expected verified body, got {other:?}"),
        };

        assert_eq!(
            action.cwd.to_abs_path().unwrap().as_path(),
            worktree_dir.as_path()
        );

        let source_path = PathUri::from_host_native_path(worktree_dir.join(source_name))
            .expect("absolute test path");
        let change = action
            .changes()
            .get(&source_path)
            .expect("source file change present");

        match change {
            ApplyPatchFileChange::Update { move_path, .. } => {
                let expected_move_path =
                    PathUri::from_host_native_path(worktree_dir.join(dest_name))
                        .expect("absolute test path");
                assert_eq!(move_path.as_ref(), Some(&expected_move_path));
            }
            other => panic!("expected update change, got {other:?}"),
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&worktree_dir, session_dir.path().join("link")).unwrap();
            let ambiguous = shell_script
                .replace(worktree_rel, "link")
                .replace(dest_name, "../renamed.txt");
            let result = maybe_parse_apply_patch_verified(
                &args_bash(&ambiguous),
                &cwd,
                LOCAL_FS.as_ref(),
                /*sandbox*/ None,
            )
            .await;
            assert_matches!(
                result,
                MaybeApplyPatchVerified::CorrectnessError(error) if error.to_string().contains("Ambiguous")
            );
        }
    }

    #[tokio::test]
    async fn test_unreadable_destinations_still_verify() {
        let session_dir = tempdir().unwrap();
        fs::write(session_dir.path().join("binary.dat"), [0xff, 0xfe, 0xfd]).unwrap();
        let cwd = PathUri::from_host_native_path(session_dir.path()).expect("absolute test path");
        let add_argv = vec![
            "apply_patch".to_string(),
            "*** Begin Patch\n*** Add File: binary.dat\n+text\n*** End Patch".to_string(),
        ];
        fs::write(session_dir.path().join("source.txt"), "before\n").unwrap();
        let move_argv = vec![
            "apply_patch".to_string(),
            "*** Begin Patch\n*** Update File: source.txt\n*** Move to: binary.dat\n@@\n-before\n+after\n*** End Patch".to_string(),
        ];

        for argv in [add_argv, move_argv] {
            let result = maybe_parse_apply_patch_verified(
                &argv,
                &cwd,
                LOCAL_FS.as_ref(),
                /*sandbox*/ None,
            )
            .await;

            assert!(matches!(result, MaybeApplyPatchVerified::Body(_)));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_delete_symlink_still_verifies() {
        use std::os::unix::fs::symlink;

        let session_dir = tempdir().unwrap();
        fs::write(session_dir.path().join("target.txt"), "target\n").unwrap();
        symlink(
            session_dir.path().join("target.txt"),
            session_dir.path().join("link.txt"),
        )
        .unwrap();
        let argv = vec![
            "apply_patch".to_string(),
            "*** Begin Patch\n*** Delete File: link.txt\n*** End Patch".to_string(),
        ];

        let result = maybe_parse_apply_patch_verified(
            &argv,
            &PathUri::from_host_native_path(session_dir.path()).expect("absolute test path"),
            LOCAL_FS.as_ref(),
            /*sandbox*/ None,
        )
        .await;

        assert!(matches!(result, MaybeApplyPatchVerified::Body(_)));
    }
}
