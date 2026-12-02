//! Onboarding screen orchestration and top-level keyboard routing.
//!
//! The onboarding flow is a small state machine over visible steps
//! (welcome/auth/trust/GovCloud). This module decides which step receives key/paste
//! events and enforces flow-level safety rules that cut across individual step
//! widgets. Folder-entry consent reuses this same event loop for startup and in-app navigation.
//!
//! In particular, onboarding quit handling has a text-entry guard for API-key
//! input: the printable `q` quit key is treated as text input while the user is
//! editing a non-empty API-key field, while control/alt chords remain available
//! as explicit exit shortcuts.

use codex_app_server_client::AppServerEvent;
use codex_app_server_client::AppServerRequestHandle;
use codex_app_server_protocol::ClientRequest;
use codex_app_server_protocol::ConfigBatchWriteParams;
use codex_app_server_protocol::GatewayOAuthPrompt;
use codex_app_server_protocol::RequestId;
use codex_app_server_protocol::ServerNotification;
use codex_exec_server::LOCAL_FS;
use codex_git_utils::resolve_root_git_project_for_trust;
use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::prelude::Widget;
use ratatui::style::Color;
use ratatui::widgets::Clear;
use ratatui::widgets::WidgetRef;

use codex_protocol::config_types::ForcedLoginMethod;

use crate::LoginStatus;
use crate::app_server_session::AppServerSession;
use crate::clipboard_copy::CopyFormat;
use crate::clipboard_copy::CopyStatus;
use crate::config_update::RemoteProjectTrust;
use crate::config_update::format_config_error;
use crate::config_update::replace_config_value;
use crate::config_update::write_trusted_project;
use crate::empty_state_animation::Presentation;
use crate::key_hint::KeyBindingListExt;
use crate::legacy_core::config::Config;
use crate::onboarding::auth::AuthModeWidget;
use crate::onboarding::auth::SignInOption;
use crate::onboarding::auth::SignInState;
use crate::onboarding::bedrock::BedrockState;
use crate::onboarding::keys;
use crate::onboarding::trust_directory::TrustDirectorySelection;
use crate::onboarding::trust_directory::TrustDirectoryWidget;
use crate::onboarding::welcome::WelcomeWidget;
use crate::startup_draft::StartupCancelled;
use crate::terminal_program_status::StartupDialog;
use crate::tui::FrameRequester;
use crate::tui::MouseCapture;
use crate::tui::Tui;
use crate::tui::TuiEvent;
use color_eyre::eyre::Result;
use color_eyre::eyre::WrapErr;
use std::ops::ControlFlow;
use std::sync::Arc;
use std::sync::RwLock;
use uuid::Uuid;

#[path = "directory_trust.rs"]
mod directory_trust;
pub(crate) use directory_trust::DirectoryTrustOptions;
pub(crate) use directory_trust::check_directory_trust;

#[allow(clippy::large_enum_variant)]
enum Step {
    Welcome(WelcomeWidget),
    Auth(AuthModeWidget),
    GatewayDevice(GatewayOAuthPrompt),
    TrustDirectory(TrustDirectoryWidget),
    GovCloudGuidance {
        state: BedrockState,
        acknowledged: bool,
    },
}

pub(crate) trait KeyboardHandler {
    fn handle_key_event(&mut self, key_event: KeyEvent);
    fn handle_paste(&mut self, _pasted: String) {}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StepState {
    Hidden,
    InProgress,
    Complete,
}

pub(crate) trait StepStateProvider {
    fn get_step_state(&self) -> StepState;
}

pub(crate) struct OnboardingScreen {
    request_frame: FrameRequester,
    steps: Vec<Step>,
    remote_trust_key: Option<String>,
    is_done: bool,
    should_exit: bool,
}

pub(crate) struct OnboardingScreenArgs {
    pub show_trust_screen: bool,
    pub remote_project_trust: Option<RemoteProjectTrust>,
    pub show_login_screen: bool,
    pub bedrock_setup_enabled: bool,
    pub gcp_setup_enabled: bool,
    pub gateway_setup_enabled: bool,
    pub login_status: LoginStatus,
    pub app_server_target: crate::AppServerTarget,
    pub app_server_request_handle: Option<AppServerRequestHandle>,
    pub config: Config,
    pub local_settings: crate::local_settings::LocalSettings,
}

#[derive(Default)]
pub(crate) struct OnboardingResult {
    pub directory_trust_persisted: bool,
    pub selected_gateway: Option<String>,
    pub should_exit: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct TextEntryContext {
    /// Whether onboarding is currently rendering a text-entry state.
    active: bool,
    /// Whether printable quit shortcuts should be consumed as text input.
    has_text: bool,
}

impl OnboardingScreen {
    pub(crate) async fn new(tui: &mut Tui, args: OnboardingScreenArgs) -> Self {
        let OnboardingScreenArgs {
            show_trust_screen,
            remote_project_trust,
            show_login_screen,
            bedrock_setup_enabled,
            gcp_setup_enabled,
            gateway_setup_enabled,
            login_status,
            app_server_target,
            app_server_request_handle,
            config,
            local_settings,
        } = args;
        let cwd = config.cwd.to_path_buf();
        let remote_trust_key = remote_project_trust
            .as_ref()
            .map(|project| project.trust_key.clone());
        let auth_config = config.auth_config();
        let mut steps: Vec<Step> = Vec::new();
        steps.push(Step::Welcome(WelcomeWidget::new(
            !matches!(login_status, LoginStatus::NotAuthenticated),
            tui.frame_requester(),
            local_settings.tui.animations && local_settings.tui.effects.welcome,
        )));
        #[cfg(target_os = "windows")]
        let show_windows_create_sandbox_hint = if show_trust_screen
            && remote_project_trust.is_none()
            && let Some(handle) = &app_server_request_handle
        {
            crate::windows_sandbox::WindowsSandboxConfig::read(
                handle.clone(),
                config.cwd.display().to_string(),
            )
            .await
            .is_ok_and(|state| !state.is_enabled())
        } else {
            false
        };
        #[cfg(not(target_os = "windows"))]
        let show_windows_create_sandbox_hint = false;
        if show_login_screen {
            let highlighted_mode =
                if auth_config.is_login_method_allowed(ForcedLoginMethod::Chatgpt) {
                    SignInOption::ChatGpt
                } else {
                    SignInOption::OtherMethods
                };
            if let Some(app_server_request_handle) = app_server_request_handle {
                steps.push(Step::Auth(AuthModeWidget {
                    request_frame: tui.frame_requester(),
                    highlighted_mode,
                    activation_key_guard: None,
                    error: Arc::new(RwLock::new(None)),
                    sign_in_state: Arc::new(RwLock::new(SignInState::PickMode)),
                    login_status,
                    app_server_target,
                    app_server_request_handle,
                    auth_config,
                    bedrock_setup_enabled,
                    gcp_setup_enabled,
                    gateway_setup_enabled,
                    gateway: None,
                    animations_enabled: local_settings.tui.animations
                        && local_settings.tui.effects.shimmer,
                    animations_suppressed: std::cell::Cell::new(false),
                }));
            } else {
                tracing::warn!("skipping onboarding login step without app-server request handle");
            }
        }
        let highlighted = TrustDirectorySelection::Trust;
        if show_trust_screen {
            let (cwd, trust_target) = match remote_project_trust {
                Some(RemoteProjectTrust {
                    cwd, trust_target, ..
                }) => (cwd, trust_target),
                None => {
                    let trust_target =
                        resolve_root_git_project_for_trust(LOCAL_FS.as_ref(), &config.cwd)
                            .await
                            .map(Into::into)
                            .unwrap_or_else(|| cwd.clone());
                    (cwd, trust_target)
                }
            };
            steps.push(Step::TrustDirectory(TrustDirectoryWidget {
                restricted: false,
                existing_task: false,
                cancel: super::trust_directory::TrustCancelAction::Quit,
                cwd,
                trust_target,
                show_windows_create_sandbox_hint,
                should_quit: false,
                selection: None,
                highlighted,
                error: None,
            }))
        }
        Self {
            request_frame: tui.frame_requester(),
            steps,
            remote_trust_key,
            is_done: false,
            should_exit: false,
        }
    }

    fn current_steps_mut(&mut self) -> Vec<&mut Step> {
        let mut out: Vec<&mut Step> = Vec::new();
        for step in self.steps.iter_mut() {
            match step.get_step_state() {
                StepState::Hidden => continue,
                StepState::Complete => out.push(step),
                StepState::InProgress => {
                    out.push(step);
                    break;
                }
            }
        }
        out
    }

    fn current_steps(&self) -> Vec<&Step> {
        let mut out: Vec<&Step> = Vec::new();
        for step in self.steps.iter() {
            match step.get_step_state() {
                StepState::Hidden => continue,
                StepState::Complete => out.push(step),
                StepState::InProgress => {
                    out.push(step);
                    break;
                }
            }
        }
        out
    }

    fn should_suppress_animations(&self) -> bool {
        // Freeze the whole onboarding screen when auth is showing copyable login
        // material so terminal selection is not interrupted by redraws.
        self.current_steps().into_iter().any(|step| match step {
            Step::Auth(widget) => widget.should_suppress_animations(),
            Step::GatewayDevice(_) => true,
            Step::Welcome(_) | Step::TrustDirectory(_) | Step::GovCloudGuidance { .. } => false,
        })
    }

    fn is_auth_in_progress(&self) -> bool {
        self.steps.iter().any(|step| {
            matches!(step, Step::Auth(_) | Step::GatewayDevice(_))
                && matches!(step.get_step_state(), StepState::InProgress)
        })
    }

    pub(crate) fn is_done(&self) -> bool {
        self.is_done
            || !self
                .steps
                .iter()
                .any(|step| matches!(step.get_step_state(), StepState::InProgress))
    }

    pub fn should_exit(&self) -> bool {
        self.should_exit
    }

    /// Check whether the first unfinished onboarding step can grant directory trust.
    fn is_trust_step_active(&self) -> bool {
        self.steps
            .iter()
            .find(|step| matches!(step.get_step_state(), StepState::InProgress))
            .is_some_and(|step| matches!(step, Step::TrustDirectory(_)))
    }

    fn cancel_auth_if_active(&self) {
        for step in &self.steps {
            if let Step::Auth(widget) = step {
                widget.cancel_active_attempt();
            }
        }
    }

    pub(super) fn auth_widget_mut(&mut self) -> Option<&mut AuthModeWidget> {
        self.steps.iter_mut().find_map(|step| match step {
            Step::Auth(widget) => Some(widget),
            Step::Welcome(_)
            | Step::TrustDirectory(_)
            | Step::GovCloudGuidance { .. }
            | Step::GatewayDevice(_) => None,
        })
    }

    fn handle_app_server_notification(&mut self, notification: ServerNotification) {
        match notification {
            ServerNotification::AccountLoginCompleted(notification) => {
                if let Some(widget) = self.auth_widget_mut() {
                    widget.on_account_login_completed(notification);
                }
            }
            ServerNotification::GatewayOAuthChanged(notification) => {
                if let Some(widget) = self.auth_widget_mut() {
                    widget.on_gateway_oauth_changed(notification);
                }
            }
            ServerNotification::AccountUpdated(notification) => {
                if let Some(widget) = self.auth_widget_mut() {
                    widget.on_account_updated(notification);
                }
            }
            _ => {}
        }
    }

    fn text_entry_context(&self) -> TextEntryContext {
        self.steps
            .iter()
            .find_map(|step| {
                if let Step::Auth(widget) = step {
                    Some(TextEntryContext {
                        active: widget.is_text_entry_active(),
                        has_text: widget.should_suppress_printable_quit(),
                    })
                } else {
                    None
                }
            })
            .unwrap_or_default()
    }
}

impl KeyboardHandler for OnboardingScreen {
    /// Route key events to onboarding steps while preserving text-entry safety.
    ///
    /// OpenAI API-key entry suppresses printable quit bindings after typing
    /// starts, while cloud provider fields suppress them from the first character.
    /// Control/alt quit chords still work as emergency exits.
    fn handle_key_event(&mut self, key_event: KeyEvent) {
        if key_event.kind == KeyEventKind::Release {
            if let Some(widget) = self.auth_widget_mut() {
                widget.handle_key_event(key_event);
            }
            return;
        }
        let text_entry_context = self.text_entry_context();
        let should_quit = key_event.kind == KeyEventKind::Press
            && (keys::QUIT.is_pressed(key_event)
                || matches!(self.steps.as_slice(), [Step::GatewayDevice(_)])
                    && keys::CANCEL.is_pressed(key_event))
            && !suppress_quit_while_typing(key_event, text_entry_context);
        if should_quit {
            if self.is_auth_in_progress() {
                self.cancel_auth_if_active();
                // If the user cancels the auth menu, exit the app rather than
                // leave the user at a prompt in an unauthed state.
                self.should_exit = true;
            } else if self.is_trust_step_active()
                || self
                    .steps
                    .iter()
                    .any(|step| matches!(step, Step::GovCloudGuidance { .. }))
            {
                self.should_exit = true;
            }
            self.is_done = true;
        } else {
            if let Some(Step::Welcome(widget)) = self
                .steps
                .iter_mut()
                .find(|step| matches!(step, Step::Welcome(_)))
            {
                widget.handle_key_event(key_event);
            }
            if let Some(active_step) = self.current_steps_mut().into_iter().last() {
                active_step.handle_key_event(key_event);
            }
            if self.steps.iter().any(|step| {
                if let Step::TrustDirectory(widget) = step {
                    widget.should_quit()
                } else {
                    false
                }
            }) {
                self.should_exit = true;
                self.is_done = true;
            }
        }
        self.request_frame.schedule_frame();
    }

    fn handle_paste(&mut self, pasted: String) {
        if pasted.is_empty() {
            return;
        }

        if let Some(active_step) = self.current_steps_mut().into_iter().last() {
            active_step.handle_paste(pasted);
        }
        self.request_frame.schedule_frame();
    }
}

/// Returns `true` when a quit shortcut should be ignored as text input.
///
/// This only applies when the active text-entry state suppresses printable quit
/// shortcuts and the key has no control/alt modifiers.
fn suppress_quit_while_typing(key_event: KeyEvent, text_entry_context: TextEntryContext) -> bool {
    text_entry_context.active
        && text_entry_context.has_text
        && matches!(key_event.code, KeyCode::Char(_))
        && !key_event
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

impl WidgetRef for &OnboardingScreen {
    fn render_ref(&self, area: Rect, buf: &mut Buffer) {
        let suppress_animations = self.should_suppress_animations();
        let logo_presentation = if suppress_animations {
            Presentation::Hidden
        } else if self.text_entry_context().active {
            Presentation::Faded
        } else {
            Presentation::Animated
        };
        for step in self.current_steps() {
            match step {
                Step::Welcome(widget) => widget.set_presentation(logo_presentation),
                Step::Auth(widget) => widget.set_animations_suppressed(suppress_animations),
                Step::TrustDirectory(_)
                | Step::GovCloudGuidance { .. }
                | Step::GatewayDevice(_) => {}
            }
        }

        Clear.render(area, buf);
        // Render steps top-to-bottom, measuring each step's height dynamically.
        let mut y = area.y;
        let bottom = area.y.saturating_add(area.height);
        let width = area.width;

        // Helper to scan a temporary buffer and return number of used rows.
        fn used_rows(tmp: &Buffer, width: u16, height: u16) -> u16 {
            if width == 0 || height == 0 {
                return 0;
            }
            let mut last_non_empty: Option<u16> = None;
            for yy in 0..height {
                let mut any = false;
                for xx in 0..width {
                    let cell = &tmp[(xx, yy)];
                    let has_symbol = !cell.symbol().trim().is_empty();
                    let has_style = cell.fg != Color::Reset
                        || cell.bg != Color::Reset
                        || !cell.modifier.is_empty();
                    if has_symbol || has_style {
                        any = true;
                        break;
                    }
                }
                if any {
                    last_non_empty = Some(yy);
                }
            }
            last_non_empty.map(|v| v + 2).unwrap_or(0)
        }

        let mut i = 0usize;
        let current_steps = self.current_steps();

        while i < current_steps.len() && y < bottom {
            let step = &current_steps[i];
            let max_h = bottom.saturating_sub(y);
            if max_h == 0 || width == 0 {
                break;
            }
            let scratch_area = Rect::new(0, 0, width, max_h);
            let mut scratch = Buffer::empty(scratch_area);
            if let Step::Welcome(widget) = step {
                widget.update_layout_area(scratch_area);
            }
            step.render_ref(scratch_area, &mut scratch);
            let h = used_rows(&scratch, width, max_h).min(max_h);
            if h > 0 {
                let target = Rect {
                    x: area.x,
                    y,
                    width,
                    height: h,
                };
                Clear.render(target, buf);
                step.render_ref(target, buf);
                y = y.saturating_add(h);
            }
            i += 1;
        }
    }
}

impl KeyboardHandler for Step {
    fn handle_key_event(&mut self, key_event: KeyEvent) {
        match self {
            Step::GatewayDevice(_) => {}
            Step::Welcome(widget) => widget.handle_key_event(key_event),
            Step::Auth(widget) => widget.handle_key_event(key_event),
            Step::TrustDirectory(widget) => widget.handle_key_event(key_event),
            Step::GovCloudGuidance {
                state,
                acknowledged,
            } => {
                *acknowledged = state.handle_guidance_key_event(&key_event);
            }
        }
    }

    fn handle_paste(&mut self, pasted: String) {
        match self {
            Step::Welcome(_) | Step::GovCloudGuidance { .. } | Step::GatewayDevice(_) => {}
            Step::Auth(widget) => widget.handle_paste(pasted),
            Step::TrustDirectory(widget) => widget.handle_paste(pasted),
        }
    }
}

impl StepStateProvider for Step {
    fn get_step_state(&self) -> StepState {
        match self {
            Step::GatewayDevice(_) => StepState::InProgress,
            Step::Welcome(w) => w.get_step_state(),
            Step::Auth(w) => w.get_step_state(),
            Step::TrustDirectory(w) => w.get_step_state(),
            Step::GovCloudGuidance { acknowledged, .. } => {
                if *acknowledged {
                    StepState::Complete
                } else {
                    StepState::InProgress
                }
            }
        }
    }
}

impl WidgetRef for Step {
    fn render_ref(&self, area: Rect, buf: &mut Buffer) {
        match self {
            Step::Welcome(widget) => {
                widget.render_ref(area, buf);
            }
            Step::Auth(widget) => {
                widget.render_ref(area, buf);
            }
            Step::TrustDirectory(widget) => {
                widget.render_ref(area, buf);
            }
            Step::GatewayDevice(prompt) => render_gateway_device_prompt(prompt, area, buf),
            Step::GovCloudGuidance { state, .. } => state.render(area, buf, /*error*/ None),
        }
    }
}

pub(crate) fn render_gateway_device_prompt(
    prompt: &GatewayOAuthPrompt,
    area: Rect,
    buf: &mut Buffer,
) {
    super::auth::render_device_code_prompt(
        area,
        buf,
        "  Sign in to your gateway".into(),
        Some((&prompt.verification_url, &prompt.user_code)),
        [
            "  1. Open this link in a browser",
            "  2. Enter this one-time code when prompted",
        ],
        keys::CANCEL[0],
    );
}

pub(crate) async fn run_gateway_device_login(
    tui: &mut Tui,
    server: &mut AppServerSession,
    prompt: GatewayOAuthPrompt,
) -> Result<()> {
    let screen = OnboardingScreen {
        request_frame: tui.frame_requester(),
        steps: vec![Step::GatewayDevice(prompt)],
        remote_trust_key: None,
        is_done: false,
        should_exit: false,
    };
    let result = run_onboarding_screen(
        screen,
        /*app_server_request_handle*/ None,
        Some(server),
        tui,
    )
    .await
    .and_then(|result| {
        if result.should_exit {
            Err(std::io::Error::new(std::io::ErrorKind::Interrupted, StartupCancelled).into())
        } else {
            Ok(())
        }
    });
    if result.is_err() {
        crate::device_login::cancel(server).await;
    }
    result
}

pub(crate) async fn run_gov_cloud_guidance(tui: &mut Tui) -> Result<()> {
    let screen = OnboardingScreen {
        request_frame: tui.frame_requester(),
        steps: vec![Step::GovCloudGuidance {
            state: BedrockState::guidance(),
            acknowledged: false,
        }],
        remote_trust_key: None,
        is_done: false,
        should_exit: false,
    };
    let result = run_onboarding_screen(
        screen, /*app_server_request_handle*/ None, /*app_server*/ None, tui,
    )
    .await?;
    if result.should_exit {
        return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, StartupCancelled).into());
    }
    Ok(())
}

pub(crate) async fn run_onboarding_app(
    args: OnboardingScreenArgs,
    app_server: Option<&mut AppServerSession>,
    tui: &mut Tui,
) -> Result<OnboardingResult> {
    let request_handle = args.app_server_request_handle.clone();
    let screen = OnboardingScreen::new(tui, args).await;
    run_onboarding_screen(screen, request_handle, app_server, tui).await
}

pub(super) async fn run_onboarding_screen(
    onboarding_screen: OnboardingScreen,
    app_server_request_handle: Option<AppServerRequestHandle>,
    app_server: Option<&mut AppServerSession>,
    tui: &mut Tui,
) -> Result<OnboardingResult> {
    // Let the terminal select and copy login URLs and device codes, even in fullscreen mode.
    let previous_mouse_capture = tui.mouse_capture;
    let result = match tui.set_mouse_capture(MouseCapture::Disabled) {
        Ok(()) => {
            run_onboarding_screen_inner(
                onboarding_screen,
                app_server_request_handle,
                app_server,
                tui,
            )
            .await
        }
        Err(error) => Err(error.into()),
    };
    let restore = tui.set_mouse_capture(previous_mouse_capture);
    result.and_then(|result| restore.map(|()| result).map_err(Into::into))
}

// A queued confirmation must not accept a disconnected folder, even when opening
// restricted would complete without an RPC. Leave the disconnect event for the app.
async fn folder_input(
    closed: impl Future<Output = ()>,
    input: impl Future<Output = Option<TuiEvent>>,
) -> ControlFlow<(), Option<TuiEvent>> {
    tokio::select! {
        biased;
        () = closed => ControlFlow::Break(()),
        event = input => ControlFlow::Continue(event),
    }
}

async fn run_onboarding_screen_inner(
    mut onboarding_screen: OnboardingScreen,
    app_server_request_handle: Option<AppServerRequestHandle>,
    mut app_server: Option<&mut AppServerSession>,
    tui: &mut Tui,
) -> Result<OnboardingResult> {
    use tokio_stream::StreamExt;
    let mut directory_trust_persisted = false;
    // One-time guard to fully clear the screen after ChatGPT login success message is shown
    let mut did_full_clear_after_success = false;
    let mut pending_copy: Option<(u64, String)> = None;

    tui.draw(u16::MAX, |frame| {
        frame.render_widget_ref(&onboarding_screen, frame.area());
    })?;

    tui.discard_pending_input_before_interactive_screen()?;
    let mut tui_events = tui.input_stream();
    let mut trust_step_was_active = onboarding_screen.is_trust_step_active();

    let folder_connection = match (
        &app_server_request_handle,
        onboarding_screen.steps.as_slice(),
    ) {
        (Some(AppServerRequestHandle::Remote(handle)), [Step::TrustDirectory(_)]) => Some(handle),
        _ => None,
    };

    while !onboarding_screen.is_done() {
        tui_events
            .dialog_status
            .set(trust_step_was_active.then_some(StartupDialog::Trust));
        tokio::select! {
            () = async {
                match onboarding_screen.auth_widget_mut() {
                    Some(auth) => auth.advance_gateway_request().await,
                    None => std::future::pending().await,
                }
            } => {}
            event = async {
                let input = tui_events.next();
                match folder_connection {
                    Some(handle) => folder_input(handle.closed(), input).await,
                    None => ControlFlow::Continue(input.await),
                }
            } => {
                let ControlFlow::Continue(event) = event else {
                    tui.discard_pending_input_before_interactive_screen()?;
                    return Ok(OnboardingResult {
                        should_exit: true,
                        ..Default::default()
                    });
                };
                if let Some(event) = event {
                    tui.screen_size_for_event(&event)?;
                    match event {
                        TuiEvent::Key(key_event) => {
                            let key_event = crate::key_hint::base_layout_shortcut(key_event).unwrap_or(key_event);
                            let copy_link = if key_event.kind == KeyEventKind::Press
                                && keys::COPY_LINK.is_pressed(key_event)
                                && let Some(Step::Auth(widget)) = onboarding_screen.current_steps().last()
                                && let Ok(state) = widget.sign_in_state.read()
                                && let SignInState::ChatGptContinueInBrowser(state) = &*state
                                && !state.auth_url.is_empty()
                            {
                                Some((state.login_id.clone(), Arc::<str>::from(state.auth_url.as_str())))
                            } else {
                                None
                            };
                            if let Some((login_id, url)) = copy_link {
                                let result = tui.clipboard.copy(url, CopyFormat::PlainText, tui.frame_requester());
                                let message = match result {
                                    Ok(CopyStatus::Pending(id)) => {
                                        pending_copy = Some((id, login_id));
                                        "Copying link…".to_string()
                                    }
                                    Ok(CopyStatus::Busy) => "Clipboard busy; try again".to_string(),
                                    Ok(CopyStatus::Confirmed) => "Copied link to clipboard".to_string(),
                                    Ok(CopyStatus::Unconfirmed) => "Copy requested; check your clipboard".to_string(),
                                    Err(error) => format!("Could not copy link: {error}"),
                                };
                                if let Some(Step::Auth(widget)) = onboarding_screen.current_steps_mut().into_iter().last() {
                                    *widget.error.write().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(message);
                                }
                                tui.frame_requester().schedule_frame();
                            } else {
                                onboarding_screen.handle_key_event(key_event);
                            }
                            if trust_step_was_active && !onboarding_screen.is_trust_step_active() {
                                tui_events.dialog_status.clear();
                            }
                            if !directory_trust_persisted {
                                directory_trust_persisted = persist_selected_trust(
                                    &mut onboarding_screen,
                                    app_server_request_handle.clone(),
                                )
                                .await;
                            }
                        }
                        TuiEvent::Paste(text) => {
                            onboarding_screen.handle_paste(text);
                        }
                        TuiEvent::Draw
                        | TuiEvent::Resume
                        | TuiEvent::Resize(_)
                        | TuiEvent::FocusGained
                        | TuiEvent::FocusLost => {
                            if let Some((id, result)) = tui.clipboard.poll().cloned()
                                && let Some((pending_id, login_id)) = &pending_copy
                                && id == *pending_id
                            {
                                if let Some(Step::Auth(widget)) = onboarding_screen.current_steps_mut().into_iter().last()
                                    && widget.sign_in_state.read().is_ok_and(|state| {
                                        matches!(&*state, SignInState::ChatGptContinueInBrowser(state) if state.login_id == *login_id)
                                    })
                                {
                                    let message = match result {
                                        Ok(CopyStatus::Confirmed) => "Copied link to clipboard".to_string(),
                                        Ok(CopyStatus::Unconfirmed) => "Copy requested; check your clipboard".to_string(),
                                        Ok(CopyStatus::Busy | CopyStatus::Pending(_)) => "Clipboard busy; try again".to_string(),
                                        Err(error) => format!("Could not copy link: {error}"),
                                    };
                                    *widget.error.write().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(message);
                                }
                                pending_copy = None;
                            }
                            for step in &onboarding_screen.steps {
                                if let Step::Welcome(widget) = step {
                                    widget.handle_draw_event(&event, tui.is_terminal_focused());
                                }
                            }
                            if !did_full_clear_after_success
                                && onboarding_screen.steps.iter().any(|step| {
                                    if let Step::Auth(w) = step {
                                        w.sign_in_state.read().is_ok_and(|g| {
                                            matches!(&*g, super::auth::SignInState::ChatGptSuccessMessage)
                                        })
                                    } else {
                                        false
                                    }
                                })
                            {
                                // Reset any lingering SGR (underline/color) before clearing
                                let _ = ratatui::crossterm::execute!(
                                    std::io::stdout(),
                                    ratatui::crossterm::style::SetAttribute(
                                        ratatui::crossterm::style::Attribute::Reset
                                    ),
                                    ratatui::crossterm::style::SetAttribute(
                                        ratatui::crossterm::style::Attribute::NoUnderline
                                    ),
                                    ratatui::crossterm::style::SetForegroundColor(
                                        ratatui::crossterm::style::Color::Reset
                                    ),
                                    ratatui::crossterm::style::SetBackgroundColor(
                                        ratatui::crossterm::style::Color::Reset
                                    )
                                );
                                let _ = tui.terminal.clear();
                                did_full_clear_after_success = true;
                            }
                            tui.draw(u16::MAX, |frame| {
                                frame.render_widget_ref(&onboarding_screen, frame.area());
                            })?;
                        }
                        TuiEvent::Mouse(_) => {}
                    }
                } else {
                    return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, StartupCancelled).into());
                }
            }
            event = async {
                match app_server.as_mut() {
                    Some(app_server) => app_server.next_event().await,
                    None => None,
                }
            }, if app_server.is_some() => {
                let Some(event) = event else {
                    return Err(color_eyre::eyre::eyre!(super::SETUP_CONNECTION_LOST));
                };
                if let (Some(server), [Step::GatewayDevice(prompt)]) = (app_server.as_deref(), onboarding_screen.steps.as_slice()) {
                    onboarding_screen.is_done = crate::device_login::handle_event_during_device_login(
                        prompt,
                        event.event,
                        &server.request_handle(),
                    ).await?;
                } else {
                    match event.event {
                        AppServerEvent::ServerNotification(notification) => {
                            onboarding_screen.handle_app_server_notification(*notification);
                        }
                        AppServerEvent::Disconnected { message } => {
                            return Err(color_eyre::eyre::eyre!(message));
                        }
                        AppServerEvent::CloudInventoryChanged(_)
                        | AppServerEvent::ThreadStreamReconnected(_)
                | AppServerEvent::ThreadStreamDisconnected(_)
                        | AppServerEvent::Lagged { .. }
                        | AppServerEvent::ServerRequest(_) => {}
                    }
                }
            }
        }

        discard_pending_input_on_trust_step_transition(
            &onboarding_screen,
            &mut trust_step_was_active,
            |onboarding_screen| {
                tui.draw(u16::MAX, |frame| {
                    frame.render_widget_ref(onboarding_screen, frame.area());
                })?;
                tui.discard_pending_input_before_interactive_screen()?;
                Ok(())
            },
        )?;
    }
    // Quit shortcuts end onboarding directly. Esc and Back cancel through the folder widget.
    if onboarding_screen.should_exit()
        && let [Step::TrustDirectory(widget)] = onboarding_screen.steps.as_slice()
        && widget.cancel == super::TrustCancelAction::StartupOverview
        && !widget.should_quit()
    {
        if !tui.is_alt_screen_active()
            && let Err(err) = tui.terminal.clear()
        {
            tracing::warn!(%err, "failed to clear the cancelled folder prompt");
        }
        return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, StartupCancelled).into());
    }
    Ok(OnboardingResult {
        directory_trust_persisted,
        selected_gateway: onboarding_screen.auth_widget_mut().and_then(|widget| {
            match &*widget
                .sign_in_state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
            {
                SignInState::GatewaySelected(id) => Some(id.clone()),
                _ => None,
            }
        }),
        should_exit: onboarding_screen.should_exit(),
    })
}

/// Render a newly activated trust step before discarding keys from the preceding screen.
///
/// Once the step is active, preserve fresh navigation and confirmation input.
fn discard_pending_input_on_trust_step_transition(
    onboarding_screen: &OnboardingScreen,
    trust_step_was_active: &mut bool,
    render_and_discard: impl FnOnce(&OnboardingScreen) -> Result<()>,
) -> Result<()> {
    let trust_step_is_active = onboarding_screen.is_trust_step_active();
    if trust_step_is_active && !*trust_step_was_active {
        render_and_discard(onboarding_screen)?;
    }
    *trust_step_was_active = trust_step_is_active;
    Ok(())
}

async fn persist_selected_trust(
    onboarding_screen: &mut OnboardingScreen,
    request_handle: Option<AppServerRequestHandle>,
) -> bool {
    let Some((trust_step_index, trust_target)) = onboarding_screen
        .steps
        .iter()
        .enumerate()
        .find_map(|(index, step)| {
            if let Step::TrustDirectory(widget) = step
                && widget.selection == Some(TrustDirectorySelection::Trust)
                && !widget.restricted
            {
                return Some((index, widget.trust_target.clone()));
            }
            None
        })
    else {
        return false;
    };

    let result = match (
        request_handle,
        onboarding_screen.remote_trust_key.as_deref(),
    ) {
        (Some(request_handle), Some(project_key)) => {
            let project_key = project_key.replace('\\', "\\\\").replace('"', "\\\"");
            request_handle
                .request_typed::<serde_json::Value>(ClientRequest::ConfigBatchWrite {
                    request_id: RequestId::String(format!(
                        "tui-project-trust-write-{}",
                        Uuid::new_v4()
                    )),
                    params: ConfigBatchWriteParams {
                        edits: vec![replace_config_value(
                            format!("projects.\"{project_key}\".trust_level"),
                            serde_json::json!("trusted"),
                        )],
                        file_path: None,
                        expected_version: None,
                        reload_user_config: true,
                    },
                })
                .await
                .map(|_| ())
                .wrap_err("config/batchWrite failed while persisting remote project trust")
        }
        (Some(request_handle), None) => write_trusted_project(request_handle, &trust_target)
            .await
            .map(|_| ()),
        (None, _) => Err(color_eyre::eyre::eyre!("app server unavailable")),
    };

    match result {
        Ok(()) => true,
        Err(error) => {
            let error = format_config_error(&error);
            tracing::error!(
                "failed to persist trusted project state for {}: {error}",
                trust_target.display()
            );
            if let Step::TrustDirectory(widget) = &mut onboarding_screen.steps[trust_step_index] {
                widget.selection = None;
                widget.error = Some(format!(
                    "Failed to set trust for {}: {error}",
                    trust_target.display()
                ));
            }
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::OnboardingScreen;
    use super::Step;
    use super::StepStateProvider;
    use super::TextEntryContext;
    use super::discard_pending_input_on_trust_step_transition;
    use super::persist_selected_trust;
    use super::suppress_quit_while_typing;
    use crate::onboarding::onboarding_screen::KeyboardHandler;
    use crate::onboarding::trust_directory::TrustDirectorySelection;
    use crate::onboarding::trust_directory::TrustDirectoryWidget;
    use crate::tui::FrameRequester;
    use crossterm::event::KeyCode;
    use crossterm::event::KeyEvent;
    use crossterm::event::KeyModifiers;
    use pretty_assertions::assert_eq;
    use std::path::PathBuf;

    #[tokio::test]
    async fn folder_disconnect_wins_over_queued_enter() {
        let enter = super::TuiEvent::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let event =
            super::folder_input(std::future::ready(()), std::future::ready(Some(enter))).await;
        assert!(event.is_break());
    }

    #[test]
    fn suppresses_printable_quit_key_during_api_key_entry() {
        let suppressed = suppress_quit_while_typing(
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
            TextEntryContext {
                active: true,
                has_text: true,
            },
        );
        assert!(suppressed);
    }

    #[test]
    fn does_not_suppress_printable_quit_key_when_api_key_input_is_empty() {
        let suppressed = suppress_quit_while_typing(
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
            TextEntryContext {
                active: true,
                has_text: false,
            },
        );
        assert!(!suppressed);
    }

    #[test]
    fn does_not_suppress_control_quit_key_during_api_key_entry() {
        let suppressed = suppress_quit_while_typing(
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL),
            TextEntryContext {
                active: true,
                has_text: true,
            },
        );
        assert!(!suppressed);
    }

    #[test]
    fn does_not_suppress_when_not_in_api_key_entry() {
        let suppressed = suppress_quit_while_typing(
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE),
            TextEntryContext {
                active: false,
                has_text: true,
            },
        );
        assert!(!suppressed);
    }

    #[test]
    fn buffered_enter_is_discarded_when_trust_step_becomes_active() {
        let mut onboarding_screen = OnboardingScreen {
            request_frame: FrameRequester::test_dummy(),
            steps: vec![Step::TrustDirectory(TrustDirectoryWidget {
                restricted: false,
                existing_task: false,
                cancel: super::super::trust_directory::TrustCancelAction::Quit,
                cwd: PathBuf::from("/workspace/project"),
                trust_target: PathBuf::from("/workspace/project"),
                show_windows_create_sandbox_hint: false,
                should_quit: false,
                selection: None,
                highlighted: TrustDirectorySelection::Trust,
                error: None,
            })],
            remote_trust_key: None,
            is_done: false,
            should_exit: false,
        };

        let mut buffered_keys = vec![KeyEvent::from(KeyCode::Enter)];
        let mut trust_step_was_active = false;
        let mut drain_count = 0;
        discard_pending_input_on_trust_step_transition(
            &onboarding_screen,
            &mut trust_step_was_active,
            |_| {
                drain_count += 1;
                buffered_keys.clear();
                Ok(())
            },
        )
        .expect("discard buffered trust input");
        for key in buffered_keys {
            onboarding_screen.handle_key_event(key);
        }

        assert!(onboarding_screen.is_trust_step_active());
        let Step::TrustDirectory(widget) = &onboarding_screen.steps[0] else {
            panic!("trust step should remain present");
        };
        assert_eq!(widget.selection, None);
        assert_eq!(widget.highlighted, TrustDirectorySelection::Trust);

        let mut navigation_keys = vec![KeyEvent::from(KeyCode::Down)];
        discard_pending_input_on_trust_step_transition(
            &onboarding_screen,
            &mut trust_step_was_active,
            |_| {
                drain_count += 1;
                navigation_keys.clear();
                Ok(())
            },
        )
        .expect("retain fresh trust navigation");
        assert_eq!(drain_count, 1);
        onboarding_screen.handle_key_event(navigation_keys.remove(0));
        let Step::TrustDirectory(widget) = &onboarding_screen.steps[0] else {
            panic!("trust step should remain present");
        };
        assert_eq!(widget.highlighted, TrustDirectorySelection::Quit);
        onboarding_screen.handle_key_event(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        assert!(onboarding_screen.should_exit());
    }

    #[tokio::test]
    async fn restricted_acceptance_and_cancellation_do_not_persist_trust() {
        for key in [KeyCode::Enter, KeyCode::Esc] {
            let mut screen = OnboardingScreen {
                request_frame: FrameRequester::test_dummy(),
                steps: vec![Step::TrustDirectory(TrustDirectoryWidget {
                    restricted: true,
                    existing_task: false,
                    cancel: super::super::trust_directory::TrustCancelAction::AgentsOverview,
                    cwd: PathBuf::from("/workspace/project"),
                    trust_target: PathBuf::from("/workspace/project"),
                    show_windows_create_sandbox_hint: false,
                    should_quit: false,
                    selection: None,
                    highlighted: TrustDirectorySelection::Trust,
                    error: None,
                })],
                remote_trust_key: Some("/workspace/project".to_string()),
                is_done: false,
                should_exit: false,
            };
            screen.handle_key_event(key.into());
            assert!(!persist_selected_trust(&mut screen, /*request_handle*/ None).await);
            assert!(screen.is_done());
            assert_eq!(screen.should_exit(), key == KeyCode::Esc);
            let Step::TrustDirectory(widget) = &screen.steps[0] else {
                panic!("trust step")
            };
            assert_eq!(widget.error, None);
        }
    }

    #[tokio::test]
    async fn trust_persistence_failure_keeps_trust_step_in_progress() {
        let mut onboarding_screen = OnboardingScreen {
            request_frame: FrameRequester::test_dummy(),
            steps: vec![Step::TrustDirectory(TrustDirectoryWidget {
                restricted: false,
                existing_task: false,
                cancel: super::super::trust_directory::TrustCancelAction::Quit,
                cwd: PathBuf::from("/workspace/project"),
                trust_target: PathBuf::from("/workspace/project"),
                show_windows_create_sandbox_hint: false,
                should_quit: false,
                selection: Some(TrustDirectorySelection::Trust),
                highlighted: TrustDirectorySelection::Trust,
                error: None,
            })],
            remote_trust_key: None,
            is_done: false,
            should_exit: false,
        };

        let persisted =
            persist_selected_trust(&mut onboarding_screen, /*request_handle*/ None).await;

        assert!(!persisted);
        let Step::TrustDirectory(widget) = &onboarding_screen.steps[0] else {
            panic!("trust step should remain present");
        };
        assert_eq!(widget.selection, None);
        assert_eq!(widget.get_step_state(), super::StepState::InProgress);
        assert!(
            widget
                .error
                .as_deref()
                .is_some_and(|error| error.contains("app server unavailable"))
        );
    }
}
