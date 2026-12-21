//! Command-backed custom status line snapshots.
//!
//! The custom status line is a semantic snapshot renderer. It runs when the TUI
//! has new session/status state to show and never refreshes itself on a fixed
//! timer. Failed, timed-out, or empty command output hides the custom row.

use super::*;
use crate::backend_id::BackendId;
use crate::workspace_command::WorkspaceCommand;
use crate::workspace_command::WorkspaceCommandPlatform;
use crate::workspace_command::WorkspaceCommandRunner;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use codex_ansi_escape::ansi_escape_line;
use codex_config::types::CustomStatusLineConfig;
use codex_protocol::config_types::ApprovalsReviewer;
use codex_protocol::models::ActivePermissionProfile;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_READ_ONLY;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_WORKSPACE;
use codex_protocol::models::ManagedFileSystemPermissions;
use codex_protocol::models::PermissionProfile;
use codex_protocol::permissions::NetworkSandboxPolicy;
use serde_json::Value;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use tokio_util::sync::DropGuard;
use uuid::Uuid;

const CUSTOM_STATUS_LINE_TIMEOUT: Duration = Duration::from_secs(5);
const CUSTOM_STATUS_LINE_MAX_STDOUT_BYTES: usize = 4096;
const CUSTOM_STATUS_LINE_MAX_PADDING: u16 = 2;
const CUSTOM_STATUS_LINE_GOAL_OBJECTIVE_MAX_CHARS: usize = 240;
const DEFAULT_TERMINAL_COLUMNS: u16 = 80;
const WINDOWS_CMD_EXE: &str = r"C:\Windows\System32\cmd.exe";
const WINDOWS_POWERSHELL_EXE: &str = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";

#[derive(Default)]
pub(super) struct CustomStatusLineState {
    owner: Option<CustomStatusLineOwner>,
    pending: Option<PendingCustomStatusLine>,
    queued: Option<CustomStatusLineRequest>,
    last_request_key: Option<CustomStatusLineRequestKey>,
    project_dir_cache: Option<CustomStatusLineProjectDirCache>,
    active_turn_permissions: Option<ActiveTurnPermissions>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct ActiveTurnPermissions {
    pub(super) turn_id: Option<String>,
    payload: Value,
}

#[derive(PartialEq)]
struct CustomStatusLineOwner {
    backend: Option<BackendId>,
    thread: Option<ThreadId>,
    cwd: PathBuf,
    permissions: PermissionProfile,
}

struct PendingCustomStatusLine {
    request_id: Uuid,
    _cancel_on_drop: DropGuard,
}

struct CustomStatusLineRequest {
    request_id: Uuid,
    config: CustomStatusLineConfig,
    cwd: PathBuf,
    payload: Value,
    columns: u16,
    runner: WorkspaceCommandRunner,
    platform: WorkspaceCommandPlatform,
    permission_profile: Option<String>,
}

#[derive(Clone, PartialEq)]
struct CustomStatusLineRequestKey {
    config: CustomStatusLineConfig,
    cwd: PathBuf,
    columns: u16,
    platform: WorkspaceCommandPlatform,
    permission_profile: Option<String>,
    payload: Value,
}

#[derive(Clone)]
struct CustomStatusLineProjectDirCache {
    cwd: PathBuf,
    project_dir: PathBuf,
}

impl ChatWidget {
    pub(super) fn refresh_custom_status_line(&mut self) {
        let (Some(config), Some(runner)) = (
            self.local_settings.tui.custom_status_line.clone(),
            self.workspace_command_runner.clone(),
        ) else {
            self.invalidate_custom_status_line_requests();
            return;
        };

        if config.command.trim().is_empty()
            || self.statusline_disconnected
            || self
                .default_environment_cwd
                .as_ref()
                .is_some_and(|cwd| !cwd.is_server_local)
        {
            self.invalidate_custom_status_line_requests();
            return;
        }

        let cwd = self.status_line_workspace_cwd();
        let owner = CustomStatusLineOwner {
            backend: self.model_catalog.backend,
            thread: self.thread_id,
            cwd: cwd.clone(),
            permissions: self.config.permissions.effective_permission_profile(),
        };
        if self
            .custom_status_line_state
            .owner
            .as_ref()
            .is_some_and(|current| current != &owner)
        {
            self.invalidate_custom_status_line_requests();
        }
        self.custom_status_line_state.owner = Some(owner);
        let columns = self
            .last_rendered_width
            .get()
            .filter(|width| *width > 0)
            .unwrap_or(DEFAULT_TERMINAL_COLUMNS);
        let platform = runner.platform();
        let permission_profile = self.diff_permission_profile();
        let payload = self.custom_status_line_payload(&cwd);
        let request_key = CustomStatusLineRequestKey {
            config: config.clone(),
            cwd: cwd.clone(),
            columns,
            platform,
            permission_profile: permission_profile.clone(),
            payload: payload.clone(),
        };
        if self.custom_status_line_state.last_request_key.as_ref() == Some(&request_key) {
            return;
        }
        self.custom_status_line_state.last_request_key = Some(request_key);

        let request = CustomStatusLineRequest {
            request_id: Uuid::new_v4(),
            config,
            cwd,
            payload,
            columns,
            runner,
            platform,
            permission_profile,
        };
        if self.custom_status_line_state.pending.is_some() {
            self.custom_status_line_state.queued = Some(request);
            return;
        }
        self.spawn_custom_status_line_request(request);
    }

    pub(super) fn force_refresh_custom_status_line(&mut self) {
        self.custom_status_line_state.last_request_key = None;
        self.refresh_custom_status_line();
    }

    pub(crate) fn apply_custom_status_line_rendered(
        &mut self,
        request_id: Uuid,
        result: Option<String>,
    ) {
        if self
            .custom_status_line_state
            .pending
            .as_ref()
            .is_none_or(|pending| pending.request_id != request_id)
        {
            tracing::debug!(%request_id, "ignored stale custom status line result");
            return;
        }
        self.custom_status_line_state.pending = None;

        if let Some(request) = self.custom_status_line_state.queued.take() {
            tracing::debug!(
                %request_id,
                "ignored superseded custom status line result before queued render"
            );
            self.spawn_custom_status_line_request(request);
            return;
        }

        let padding = self
            .local_settings
            .tui
            .custom_status_line
            .as_ref()
            .map(|config| config.padding.min(CUSTOM_STATUS_LINE_MAX_PADDING))
            .unwrap_or_default();
        let line = result.and_then(|output| first_renderable_line(&output).map(ansi_escape_line));
        if line.is_none() {
            self.custom_status_line_state.last_request_key = None;
        }
        self.bottom_pane.set_custom_status_line(line, padding);
    }

    pub(crate) fn set_workspace_command_runner(&mut self, runner: WorkspaceCommandRunner) {
        self.invalidate_custom_status_line_requests();
        self.workspace_command_runner = Some(runner);
    }

    pub(crate) fn invalidate_custom_status_line_requests(&mut self) {
        self.custom_status_line_state.pending = None;
        self.custom_status_line_state.queued = None;
        self.custom_status_line_state.last_request_key = None;
        self.custom_status_line_state.owner = None;
        self.custom_status_line_state.project_dir_cache = None;
        self.bottom_pane
            .set_custom_status_line(/*status_line*/ None, /*padding*/ 0);
    }

    pub(super) fn invalidate_custom_status_line_project_dir_cache(&mut self) {
        self.custom_status_line_state.project_dir_cache = None;
    }

    fn spawn_custom_status_line_request(&mut self, request: CustomStatusLineRequest) {
        let request_id = request.request_id;
        let tx = self.app_event_tx.clone();
        let cancellation = CancellationToken::new();
        self.custom_status_line_state.pending = Some(PendingCustomStatusLine {
            request_id,
            _cancel_on_drop: cancellation.clone().drop_guard(),
        });
        tokio::spawn(async move {
            let result = render_custom_status_line_command(request, cancellation).await;
            match &result {
                Some(output) => {
                    tracing::debug!(
                        %request_id,
                        bytes = output.len(),
                        "custom status line rendered"
                    );
                }
                None => {
                    tracing::debug!(
                        %request_id,
                        "custom status line produced no renderable output"
                    );
                }
            }
            tx.send(AppEvent::CustomStatusLineRendered { request_id, result });
        });
    }

    fn custom_status_line_payload(&mut self, cwd: &Path) -> Value {
        let project_dir = self.custom_status_line_project_dir(cwd);
        let (model, effort) = self.selected_model_and_effort();
        let total_usage = self.status_line_total_usage();
        let last_usage = self
            .token_info
            .as_ref()
            .map(|info| info.last_token_usage.clone())
            .unwrap_or_default();

        json!({
            "hook_event_name": "Status",
            "session_id": self.thread_id.map(|thread_id| thread_id.to_string()),
            "version": CODEX_CLI_VERSION,
            "workspace": {
                "current_dir": cwd.display().to_string(),
                "project_dir": project_dir.display().to_string(),
            },
            "model": {
                "id": model,
                "display_name": self.model_display_name_for(&model),
            },
            "effort": {
                "level": effort.map(|effort| effort.to_string()),
            },
            "service_tier": self.current_service_tier(),
            "context_window": {
                "current_usage": token_usage_payload(&last_usage),
                "context_window_size": self.status_line_context_window_size(),
                "used_percentage": self.status_line_context_used_percent(),
                "total_input_tokens": total_usage.input_tokens,
                "total_output_tokens": total_usage.output_tokens,
                "total_tokens": total_usage.total_tokens,
            },
            "cost": {
                "total_cost_usd": null,
                "total_duration_ms": self.custom_status_line_total_duration_ms(),
            },
            "permissions": self.custom_status_line_permissions_payload(),
            "goal": self.custom_status_line_goal_payload(),
        })
    }

    fn custom_status_line_permissions_snapshot(&self) -> Value {
        let approval_policy = AskForApproval::from(self.config.permissions.approval_policy.value());
        let effective_permission_profile = self.config.permissions.effective_permission_profile();
        let active_permission_profile = self.config.permissions.active_permission_profile();
        let approvals_reviewer = self.config.approvals_reviewer;
        let yolo = has_yolo_permissions(approval_policy, &effective_permission_profile);
        let cwd = self.status_line_workspace_cwd();
        let mode = custom_status_line_permission_mode(
            approval_policy,
            approvals_reviewer,
            &effective_permission_profile,
            active_permission_profile.as_ref(),
            yolo,
            &cwd,
        );

        json!({
            "mode": mode.id,
            "label": mode.label,
            "approval_policy": approval_policy.to_core().to_string(),
            "approvals_reviewer": approvals_reviewer.to_string(),
            "active_profile_id": active_permission_profile
                .as_ref()
                .map(|profile| profile.id.as_str()),
            "active_profile_extends": active_permission_profile
                .as_ref()
                .and_then(|profile| profile.extends.as_deref()),
            "file_system": permission_profile_file_system_label(&effective_permission_profile),
            "network": effective_permission_profile.network_sandbox_policy().to_string(),
            "enforcement": effective_permission_profile.enforcement(),
            "yolo": yolo,
        })
    }

    fn custom_status_line_permissions_payload(&self) -> Value {
        let current = self.custom_status_line_permissions_snapshot();
        let Some(mut active) = self
            .custom_status_line_state
            .active_turn_permissions
            .as_ref()
            .map(|permissions| permissions.payload.clone())
        else {
            return current;
        };
        if active == current {
            return active;
        }
        let Some(active_object) = active.as_object_mut() else {
            return active;
        };
        active_object.insert("next_turn".to_string(), current);
        active
    }

    pub(super) fn capture_custom_status_line_turn_permissions(&mut self) {
        self.custom_status_line_state.active_turn_permissions = Some(ActiveTurnPermissions {
            turn_id: None,
            payload: self.custom_status_line_permissions_snapshot(),
        });
    }

    pub(super) fn ensure_custom_status_line_turn_permissions(&mut self) {
        let turn_id = self.turn_lifecycle.last_turn_id.clone();
        let same_or_unbound = self
            .custom_status_line_state
            .active_turn_permissions
            .as_ref()
            .is_some_and(|permissions| {
                permissions.turn_id.is_none() || permissions.turn_id == turn_id
            });
        if !same_or_unbound {
            self.capture_custom_status_line_turn_permissions();
        }
        if let Some(permissions) = self
            .custom_status_line_state
            .active_turn_permissions
            .as_mut()
        {
            permissions.turn_id = turn_id;
        }
    }

    pub(super) fn clear_custom_status_line_turn_permissions(&mut self) {
        self.custom_status_line_state.active_turn_permissions = None;
    }

    pub(super) fn custom_status_line_active_turn_permissions(
        &self,
    ) -> Option<ActiveTurnPermissions> {
        self.custom_status_line_state
            .active_turn_permissions
            .clone()
    }

    pub(super) fn restore_custom_status_line_active_turn_permissions(
        &mut self,
        permissions: Option<ActiveTurnPermissions>,
    ) {
        self.custom_status_line_state.active_turn_permissions = permissions;
    }

    fn custom_status_line_project_dir(&mut self, cwd: &Path) -> PathBuf {
        if let Some(cache) = &self.custom_status_line_state.project_dir_cache
            && cache.cwd == cwd
        {
            return cache.project_dir.clone();
        }

        let project_dir = if self
            .remote_connection
            .as_ref()
            .is_some_and(|connection| !connection.is_local_daemon)
        {
            cwd.to_path_buf()
        } else {
            self.status_line_project_root_for_cwd(cwd)
                .unwrap_or_else(|| self.config.cwd.as_path().to_path_buf())
        };
        self.custom_status_line_state.project_dir_cache = Some(CustomStatusLineProjectDirCache {
            cwd: cwd.to_path_buf(),
            project_dir: project_dir.clone(),
        });
        project_dir
    }

    fn custom_status_line_goal_payload(&self) -> Value {
        let Some(goal_status) = self.current_goal_status.as_ref() else {
            return Value::Null;
        };
        let goal = goal_status.snapshot(
            Instant::now(),
            self.turn_lifecycle.goal_status_active_turn_started_at,
        );

        json!({
            "objective": truncate_goal_objective(&goal.objective),
            "status": goal.status,
            "token_budget": goal.token_budget,
            "tokens_used": goal.tokens_used,
            "time_used_seconds": goal.time_used_seconds,
        })
    }

    fn custom_status_line_total_duration_ms(&self) -> Option<u64> {
        let duration = self
            .turn_runtime_metrics
            .api_calls
            .duration_ms
            .saturating_add(self.turn_runtime_metrics.tool_calls.duration_ms)
            .saturating_add(self.turn_runtime_metrics.websocket_calls.duration_ms)
            .saturating_add(self.turn_runtime_metrics.responses_api_inference_time_ms)
            .saturating_add(self.turn_runtime_metrics.responses_api_overhead_ms);
        (duration > 0).then_some(duration)
    }
}

fn token_usage_payload(usage: &TokenUsage) -> Value {
    json!({
        "input_tokens": usage.input_tokens,
        "output_tokens": usage.output_tokens,
        "cache_read_input_tokens": usage.cached_input_tokens,
        "cache_creation_input_tokens": 0,
        "total_tokens": usage.total_tokens,
    })
}

fn permission_profile_file_system_label(permission_profile: &PermissionProfile) -> &'static str {
    match permission_profile {
        PermissionProfile::Managed {
            file_system: ManagedFileSystemPermissions::Restricted { .. },
            ..
        } => "restricted",
        PermissionProfile::Managed {
            file_system: ManagedFileSystemPermissions::Unrestricted,
            ..
        } => "unrestricted",
        PermissionProfile::Disabled => "unrestricted",
        PermissionProfile::External { .. } => "external",
    }
}

fn has_yolo_permissions(
    approval_policy: AskForApproval,
    permission_profile: &PermissionProfile,
) -> bool {
    approval_policy == AskForApproval::Never
        && matches!(
            permission_profile,
            PermissionProfile::Disabled
                | PermissionProfile::Managed {
                    file_system: ManagedFileSystemPermissions::Unrestricted,
                    network: NetworkSandboxPolicy::Enabled,
                }
        )
}

struct CustomStatusLinePermissionMode {
    id: &'static str,
    label: String,
}

fn custom_status_line_permission_mode(
    approval_policy: AskForApproval,
    approvals_reviewer: ApprovalsReviewer,
    permission_profile: &PermissionProfile,
    active_permission_profile: Option<&ActivePermissionProfile>,
    yolo: bool,
    cwd: &Path,
) -> CustomStatusLinePermissionMode {
    if yolo {
        return CustomStatusLinePermissionMode {
            id: "yolo",
            label: "YOLO".to_string(),
        };
    }

    if matches_builtin_profile(
        active_permission_profile,
        permission_profile,
        BUILT_IN_PERMISSION_PROFILE_READ_ONLY,
        PermissionProfile::read_only,
        cwd,
    ) {
        return CustomStatusLinePermissionMode {
            id: "read-only",
            label: "Read Only".to_string(),
        };
    }

    if matches_builtin_profile(
        active_permission_profile,
        permission_profile,
        BUILT_IN_PERMISSION_PROFILE_WORKSPACE,
        PermissionProfile::workspace_write,
        cwd,
    ) && approval_policy == AskForApproval::OnRequest
    {
        return match approvals_reviewer {
            ApprovalsReviewer::AutoReview => CustomStatusLinePermissionMode {
                id: "auto",
                label: "Auto".to_string(),
            },
            ApprovalsReviewer::User => CustomStatusLinePermissionMode {
                id: "ask",
                label: "Ask".to_string(),
            },
        };
    }

    if active_permission_profile
        .as_ref()
        .is_some_and(|profile| profile.id == BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS)
        || permission_profile == &PermissionProfile::Disabled
    {
        return CustomStatusLinePermissionMode {
            id: "full-access",
            label: "Full Access".to_string(),
        };
    }

    CustomStatusLinePermissionMode {
        id: "custom",
        label: active_permission_profile
            .filter(|profile| !profile.id.starts_with(':'))
            .map(|profile| profile.id.clone())
            .unwrap_or_else(|| "Custom".to_string()),
    }
}

fn matches_builtin_profile(
    active_permission_profile: Option<&ActivePermissionProfile>,
    permission_profile: &PermissionProfile,
    builtin_id: &str,
    builtin_profile: fn() -> PermissionProfile,
    cwd: &Path,
) -> bool {
    match active_permission_profile {
        Some(profile) => profile.id == builtin_id,
        None => {
            let expected = builtin_profile();
            permission_profile == &expected
                || (matches!(permission_profile, PermissionProfile::Managed { .. })
                    && permission_profile.network_sandbox_policy()
                        == expected.network_sandbox_policy()
                    && permission_profile
                        .file_system_sandbox_policy()
                        .is_semantically_equivalent_to(&expected.file_system_sandbox_policy(), cwd))
        }
    }
}

fn truncate_goal_objective(objective: &str) -> String {
    if objective.chars().count() <= CUSTOM_STATUS_LINE_GOAL_OBJECTIVE_MAX_CHARS {
        return objective.to_string();
    }

    objective
        .chars()
        .take(CUSTOM_STATUS_LINE_GOAL_OBJECTIVE_MAX_CHARS.saturating_sub(3))
        .chain("...".chars())
        .collect()
}

async fn render_custom_status_line_command(
    request: CustomStatusLineRequest,
    cancellation: CancellationToken,
) -> Option<String> {
    let CustomStatusLineRequest {
        request_id: _,
        config,
        cwd,
        payload,
        columns,
        runner,
        platform,
        permission_profile,
    } = request;
    let payload = match serde_json::to_vec(&payload) {
        Ok(payload) => payload,
        Err(err) => {
            tracing::debug!(error = %err, "failed to serialize custom status line payload");
            return None;
        }
    };
    if !custom_status_line_command_allowed(config.command.as_str(), platform) {
        tracing::debug!("custom status line command is not allowed on this platform");
        return None;
    }

    let mut command = custom_status_line_workspace_command(
        config.command,
        config.env,
        cwd,
        payload,
        columns,
        platform,
    )
    .cancel_on(cancellation);
    command.permission_profile = permission_profile;
    let output = runner.run(command).await;

    match output {
        Ok(output) if output.success() => {
            Some(output.stdout).filter(|output| first_renderable_line(output).is_some())
        }
        Ok(output) => {
            tracing::debug!(
                status = output.exit_code,
                "custom status line command exited non-zero"
            );
            None
        }
        Err(err) => {
            tracing::debug!(error = %err, "custom status line command failed");
            None
        }
    }
}

fn custom_status_line_command_allowed(command: &str, platform: WorkspaceCommandPlatform) -> bool {
    match platform {
        WorkspaceCommandPlatform::Unknown => return false,
        WorkspaceCommandPlatform::Unix => return true,
        WorkspaceCommandPlatform::Windows => {}
    }

    let command = command.trim_start();
    let program = if let Some(rest) = command.strip_prefix('"') {
        let Some(end) = rest.find('"') else {
            return false;
        };
        &rest[..end]
    } else {
        let Some(program) = command.split_whitespace().next() else {
            return false;
        };
        program
    };
    let bytes = program.as_bytes();
    if program.starts_with(r"\\") {
        return true;
    }
    let Some(drive_letter) = bytes.first() else {
        return false;
    };
    matches!(bytes.get(1), Some(b':'))
        && drive_letter.is_ascii_alphabetic()
        && matches!(bytes.get(2), Some(b'\\' | b'/'))
}

fn custom_status_line_workspace_command(
    command: String,
    env: BTreeMap<String, String>,
    cwd: PathBuf,
    payload: Vec<u8>,
    columns: u16,
    platform: WorkspaceCommandPlatform,
) -> WorkspaceCommand {
    let mut workspace_command =
        WorkspaceCommand::new(platform_shell_argv(command.clone(), platform), cwd)
            .env("COLUMNS", columns.to_string())
            .env("LINES", "1")
            .timeout(CUSTOM_STATUS_LINE_TIMEOUT);
    if platform.is_windows() {
        // Windows restricted-token command/exec rejects streaming stdin and custom output caps.
        // Use a shell wrapper that decodes the bounded payload and pipes it into the configured
        // command while emitting only the first bounded status line through app-server's default
        // buffered cap.
        workspace_command = workspace_command.use_default_output_cap();
    } else {
        workspace_command = workspace_command
            .output_bytes_cap(CUSTOM_STATUS_LINE_MAX_STDOUT_BYTES)
            .stdin(payload.clone());
    }
    for (key, value) in env {
        workspace_command = workspace_command.env(key, value);
    }
    if platform.is_windows() {
        workspace_command = workspace_command
            .env("CODEX_STATUS_LINE_STDIN_BASE64", STANDARD.encode(payload))
            .env("CODEX_STATUS_LINE_COMMAND", command);
    }
    workspace_command
}

fn platform_shell_argv(command: String, platform: WorkspaceCommandPlatform) -> Vec<String> {
    if platform.is_windows() {
        let script = format!(
            concat!(
                "$payload = [Text.Encoding]::UTF8.GetString(",
                "[Convert]::FromBase64String($env:CODEX_STATUS_LINE_STDIN_BASE64)); ",
                "$firstLine = $null; ",
                "$sawLine = $false; ",
                "$commandExit = 0; ",
                "$payload | & '{windows_cmd_exe}' /C $env:CODEX_STATUS_LINE_COMMAND ",
                "| ForEach-Object {{ ",
                "if (-not $sawLine) {{ $firstLine = [string]$_; $sawLine = $true }} ",
                "}}; ",
                "$commandExit = $LASTEXITCODE; ",
                "if ($sawLine) {{ ",
                "$text = $firstLine; ",
                "if ($text.Length -gt {max_stdout_bytes}) {{ ",
                "$text.Substring(0, {max_stdout_bytes}) ",
                "}} else {{ $text }} ",
                "}}; ",
                "exit $commandExit",
            ),
            windows_cmd_exe = WINDOWS_CMD_EXE,
            max_stdout_bytes = CUSTOM_STATUS_LINE_MAX_STDOUT_BYTES
        );
        vec![
            WINDOWS_POWERSHELL_EXE.to_string(),
            "-NoProfile".to_string(),
            "-NonInteractive".to_string(),
            "-Command".to_string(),
            script,
        ]
    } else {
        vec!["sh".to_string(), "-c".to_string(), command]
    }
}

fn first_renderable_line(output: &str) -> Option<&str> {
    output
        .lines()
        .map(str::trim_end)
        .find(|line| !ansi_escape_line(line).to_string().trim().is_empty())
}

#[cfg(test)]
#[path = "custom_status_line_command_tests.rs"]
mod command_tests;

#[cfg(test)]
#[path = "custom_status_line_tests.rs"]
mod tests;
