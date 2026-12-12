//! Register saved local chats with OSC 7577. Use the native executable captured
//! at startup so a new shell's PATH cannot select another CLI or interpreter.

use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use super::thread_events::ThreadEventAttachment;
use crate::session_state::ConfirmedPermissions;
use crate::session_state::ThreadSessionState;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use codex_protocol::ThreadId;
use codex_protocol::models::PermissionProfile;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_path_uri::PathUri;
use futures::future::BoxFuture;
use sha2::Digest as _;
use sha2::Sha256;

// Stay within the minimum full sequence size supported by OSC 7577 terminals.
const MAX_REPORT_BYTES: usize = 2048;
const FRAMING_BYTES: usize = "\x1b]7577;:mac=\x1b\\".len() + 64;

#[derive(Clone, derive_more::Debug)]
#[debug("Launch([redacted])")]
pub(crate) struct Launch {
    token: String,
    executable: AbsolutePathBuf,
    no_daemon: bool,
}

impl Launch {
    fn new(token: String, executable: &AbsolutePathBuf, no_daemon: bool) -> Option<Self> {
        if !cfg!(unix)
            || executable.as_path().to_str()?.contains(char::is_control)
            || !(22..=64).contains(&token.len())
            || !token
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return None;
        }
        Some(Self {
            token,
            executable: executable.clone(),
            no_daemon,
        })
    }
}

impl crate::Cli {
    /// Use the same canonical executable the CLI retained for daemon management.
    pub fn configure_terminal_resume(&mut self, token: Option<String>) {
        self.terminal_resume = token
            .filter(|_| crate::terminal_capabilities::can_report_program_resume())
            .and_then(|token| {
                Launch::new(token, self.daemon_cli_executable.as_ref()?, self.no_daemon)
            });
    }
}

/// A restored shell may lose a command-local CODEX_HOME assignment. The default
/// directory can itself be a symlink, while explicit overrides are canonicalized.
pub(crate) fn uses_default_home(codex_home: &Path, user_home: &Path) -> bool {
    let default = user_home.join(".codex");
    default == codex_home || dunce::canonicalize(default).is_ok_and(|path| path == codex_home)
}

// An embedded client can have a richer profile than the server's projection.
// A pending edit can also differ from the permissions still in force.
#[derive(Clone, PartialEq)]
struct WriteAccess {
    server: Arc<ConfirmedPermissions>,
    local: Option<PermissionProfile>,
}

impl WriteAccess {
    fn for_session(session: &ThreadSessionState) -> Option<Self> {
        let server = session.confirmed_permissions.as_ref()?;
        (session.thread_settings_confirmed
            && session.cwd == server.cwd
            && session.runtime_workspace_roots == server.roots)
            .then(|| Self {
                server: Arc::clone(server),
                local: (session.permission_profile != server.profile)
                    .then(|| session.permission_profile.clone()),
            })
    }

    // Exclude project installations and known write grants. The terminal must
    // still verify file identity when it restores the pane after Codex exits.
    fn allows_installation(&self, exe: &Path) -> Option<()> {
        let cwd = std::fs::canonicalize(self.server.cwd.to_abs_path().ok()?).ok()?;
        let project = codex_git_utils::get_git_repo_root(&cwd);
        if exe.starts_with(project.as_deref().unwrap_or(&cwd)) {
            return None;
        }
        for root in &self.server.roots {
            // Optional workspace directories may not exist yet.
            let root = root.to_abs_path().ok()?;
            if exe.starts_with(&root)
                || (root.as_path().try_exists().ok()? && exe.starts_with(root.canonicalize().ok()?))
            {
                return None;
            }
        }
        for profile in std::iter::once(&self.server.profile).chain(&self.local) {
            let policy = profile.file_system_sandbox_policy();
            if policy.has_full_disk_write_access()
                || policy.can_write_local_path_with_cwd(exe, &cwd)
                || policy.can_write_local_path_with_cwd(exe.parent()?, &cwd)
            {
                return None;
            }
        }
        Some(())
    }
}

pub(crate) struct Reporter {
    launch: Launch,
    path: Option<PathBuf>,
    grants: Vec<WriteAccess>,
    watching: bool,
    probe: Option<BoxFuture<'static, bool>>,
    eligible: bool,
    reported: Option<(ThreadId, PathUri)>,
    invalidated: bool,
}

impl Reporter {
    pub(crate) fn new(launch: Launch) -> Box<Self> {
        Box::new(Self {
            launch,
            path: None,
            grants: Vec::new(),
            watching: false,
            probe: None,
            eligible: false,
            reported: None,
            invalidated: false,
        })
    }

    pub(crate) fn invalidate(&mut self) {
        self.invalidated = true;
        self.path = None;
        self.probe = None;
        self.eligible = false;
    }

    pub(super) async fn update_from_app(&mut self, app: &super::App, writer: &mut impl Write) {
        let mut grants = Vec::new();
        let candidate = app.terminal_resume_candidate().await;
        let parent = candidate.and_then(|(parent, mut running)| {
            grants.push(WriteAccess::for_session(&parent)?);
            // A side chat can have wider write access than its parent.
            for id in app.threads.side_threads.keys() {
                let channel = app.threads.thread_event_channels.get(id)?;
                if channel.attachment() != ThreadEventAttachment::Live {
                    return None;
                }
                let store = channel.store.try_lock().ok()?;
                running |= store.active_turn_id().is_some();
                grants.push(WriteAccess::for_session(store.session.as_ref()?)?);
            }
            // A running turn can still write to roots removed from the next turn.
            // Only keep an existing registration with unchanged grants.
            let registered = self.reported.as_ref().map(|(id, _)| *id);
            if running && (self.grants != grants || registered != Some(parent.thread_id)) {
                return None;
            }
            Some(parent)
        });
        if self.grants != grants {
            self.grants = grants;
            self.invalidate();
        }
        self.update(
            parent.as_deref(),
            app.chat_widget.has_persistable_activity(),
            writer,
        );
    }

    fn update(
        &mut self,
        session: Option<&ThreadSessionState>,
        has_activity: bool,
        writer: &mut impl Write,
    ) {
        let path = session.and_then(|s| s.rollout_path.as_deref());
        if path != self.path.as_deref() || (!self.eligible && !self.watching && has_activity) {
            self.path = path.map(Path::to_owned);
            self.watching = has_activity;
            self.eligible = false;
            // Drop the previous result and clear its record while checking the new context.
            self.probe = self.path.clone().map(|path| {
                let executable = self.launch.executable.clone();
                let grants = self.grants.clone();
                Box::pin(async move {
                    // A blank composer needs just one check. Once the first
                    // turn or rename arrives the writer may still be flushing.
                    let mut delay = Duration::from_millis(100);
                    loop {
                        if tokio::fs::metadata(&path)
                            .await
                            .is_ok_and(crate::app::is_saved_rollout)
                        {
                            return tokio::task::spawn_blocking(move || {
                                grants
                                    .iter()
                                    .all(|g| g.allows_installation(executable.as_path()).is_some())
                            })
                            .await
                            .unwrap_or(false);
                        }
                        if !has_activity {
                            return false;
                        }
                        tokio::time::sleep(delay).await;
                        delay = (delay * 2).min(Duration::from_secs(30));
                    }
                }) as BoxFuture<'static, bool>
            });
        }
        let desired = session
            .filter(|_| self.eligible)
            .map(|s| (s.thread_id, &s.cwd));
        self.publish(desired, writer);
    }

    pub(super) async fn check_save(&mut self) -> Option<()> {
        self.eligible = self.probe.as_mut()?.await;
        self.probe = None;
        Some(())
    }

    pub(crate) fn clear(&mut self, writer: &mut impl Write) {
        self.publish(/*target*/ None, writer);
    }

    fn publish(&mut self, target: Option<(ThreadId, &PathUri)>, writer: &mut impl Write) {
        let reported = self.reported.as_ref().map(|(target, cwd)| (*target, cwd));
        if reported == target && (!self.invalidated || target.is_none()) {
            return;
        }
        let time = chrono::Utc::now().timestamp();
        if time <= 0 {
            return;
        }
        let pid = std::process::id();
        let mut body = format!("pid={pid}:time={time}:");
        if let Some((thread_id, cwd)) = target {
            // Let resume choose its backend again unless the launch disabled the daemon.
            let id = thread_id.to_string();
            let exe = self.launch.executable.as_path();
            body.push_str("argv=");
            STANDARD.encode_string(exe.as_os_str().as_encoded_bytes(), &mut body);
            let flag = self.launch.no_daemon.then_some("--no-daemon");
            for arg in ["resume", &id].into_iter().chain(flag) {
                body.push(',');
                STANDARD.encode_string(arg, &mut body);
            }
            // The UUID is sufficient to resume. Omit the optional directory if
            // it cannot be represented or would make the terminal drop the report.
            if let Ok(path) = cwd.to_abs_path()
                && let Some(path) = path.as_path().to_str()
                && !path.contains(char::is_control)
            {
                let encoded = STANDARD.encode(path);
                if FRAMING_BYTES + body.len() + ":cwd=".len() + encoded.len() <= MAX_REPORT_BYTES {
                    body.push_str(":cwd=");
                    body.push_str(&encoded);
                }
            }
        } else {
            body.push_str("clear=1");
        }
        // Only the SHA-256 digest of "body:token" goes on the terminal with the body.
        let mac = Sha256::new_with_prefix(&body)
            .chain_update(b":")
            .chain_update(&self.launch.token)
            .finalize();
        let report = format!("\x1b]7577;{body}:mac={mac:x}\x1b\\");
        if report.len() <= MAX_REPORT_BYTES
            && writer.write_all(report.as_bytes()).is_ok()
            && writer.flush().is_ok()
        {
            self.reported = target.map(|(target, cwd)| (target, cwd.clone()));
            self.invalidated = false;
        }
    }
}

#[cfg(test)]
#[path = "terminal_resume_tests.rs"]
mod tests;
