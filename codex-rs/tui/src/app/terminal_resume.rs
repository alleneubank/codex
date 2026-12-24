//! Register saved local chats with OSC 7577. Use the native executable captured
//! at startup so a new shell's PATH cannot select another CLI or interpreter.

use std::ffi::OsStr;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use super::thread_events::ThreadEventAttachment;
use crate::reactive::Task;
use crate::session_state::ConfirmedPermissions;
use crate::session_state::ThreadSessionState;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use codex_app_server_protocol::AskForApproval;
use codex_protocol::ThreadId;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS;
use codex_protocol::models::PermissionProfile;
use codex_protocol::openai_models::ReasoningEffort;
use codex_terminal_detection::TerminalName;
use codex_terminal_detection::terminal_info;
use codex_utils_absolute_path::AbsolutePathBuf;
use codex_utils_cli::ApprovalModeCliArg;
use codex_utils_cli::SandboxModeCliArg;
use codex_utils_home_dir::find_auth_home_for_path;
use codex_utils_path_uri::PathUri;
use sha2::Digest as _;
use sha2::Sha256;

// Stay within the minimum full sequence size supported by OSC 7577 terminals.
const MAX_REPORT_BYTES: usize = 2048;
const FRAMING_BYTES: usize = "\x1b]7577;:mac=\x1b\\".len() + 64;
const YOLO_FLAG: &str = "--yolo";
/// The tightest launch: replaying it can only narrow what the chat may do.
const READ_ONLY_ARGS: [&str; 4] = ["--sandbox", "read-only", "--ask-for-approval", "never"];
const CONFIG_FLAG: &str = "--config";
const REX_CODEX_HOME_FLAG: &str = "--rex-codex-home";
const REX_CODEX_AUTH_HOME_FLAG: &str = "--rex-codex-auth-home";
const MAX_MODEL_ID_BYTES: usize = 128;

#[derive(Clone, derive_more::Debug)]
#[debug("Launch([redacted])")]
pub(crate) struct Launch {
    token: String,
    executable: AbsolutePathBuf,
    no_daemon: bool,
    rex: bool,
    rex_homes: Option<RexHomes>,
    rex_options: Option<RexOptions>,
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
            rex: false,
            rex_homes: None,
            rex_options: None,
        })
    }

    fn is_yolo(&self) -> bool {
        self.rex_options
            .as_ref()
            .is_some_and(|options| options.yolo)
    }
}

/// The launcher's expectations stay in argv while Rex persists the pane environment.
#[derive(Clone)]
pub(crate) struct RexHomes {
    codex: String,
    auth: String,
}

impl RexHomes {
    fn args(&self) -> impl Iterator<Item = &str> {
        [
            REX_CODEX_HOME_FLAG,
            self.codex.as_str(),
            REX_CODEX_AUTH_HOME_FLAG,
            self.auth.as_str(),
        ]
        .into_iter()
    }
}

/// Only the settings understood by both Codex and the fleet's Rex rule may be replayed.
#[derive(Clone)]
struct RexOptions {
    yolo: bool,
    read_only: bool,
    search: bool,
    model: Option<String>,
    config: Vec<String>,
}

impl RexOptions {
    fn new(
        yolo: bool,
        read_only: bool,
        search: bool,
        model: Option<&str>,
        overrides: &[(String, toml::Value)],
    ) -> Option<Self> {
        if overrides.len() > MAX_REPORT_BYTES / CONFIG_FLAG.len()
            || model.is_some_and(|id| {
                id.is_empty()
                    || id.starts_with('-')
                    || id.len() > MAX_MODEL_ID_BYTES
                    || !id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.:/".contains(&b))
            })
        {
            return None;
        }
        let config = overrides
            .iter()
            .map(|(key, value)| match (key.as_str(), value) {
                ("allow_login_shell", toml::Value::Boolean(false))
                | (
                    "shell_environment_policy.experimental_use_profile",
                    toml::Value::Boolean(false),
                ) => Some(format!("{key}=false")),
                ("features.fast_mode", toml::Value::Boolean(true)) => Some(format!("{key}=true")),
                ("shell_environment_policy.inherit", toml::Value::String(value))
                    if value == "all" =>
                {
                    Some(format!(r#"{key}="all""#))
                }
                ("service_tier", toml::Value::String(value)) if value == "fast" => {
                    Some(format!(r#"{key}="fast""#))
                }
                ("model_reasoning_effort", toml::Value::String(value)) => {
                    let effort = value.parse::<ReasoningEffort>().ok()?;
                    (!matches!(effort, ReasoningEffort::Custom(_)))
                        .then(|| format!(r#"{key}="{effort}""#))
                }
                _ => None,
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            yolo,
            read_only,
            search,
            model: model.map(str::to_owned),
            config,
        })
    }

    fn args(&self) -> impl Iterator<Item = &str> {
        self.yolo
            .then_some(YOLO_FLAG)
            .into_iter()
            .chain(
                self.read_only
                    .then_some(READ_ONLY_ARGS)
                    .into_iter()
                    .flatten(),
            )
            .chain(self.search.then_some("--search"))
            .chain(
                self.model
                    .as_deref()
                    .into_iter()
                    .flat_map(|model| ["--model", model]),
            )
            .chain(
                self.config
                    .iter()
                    .flat_map(|entry| [CONFIG_FLAG, entry.as_str()]),
            )
    }
}

#[derive(Clone, Copy)]
pub(crate) struct StartupContext<'a> {
    pub(crate) codex_home: &'a Path,
    pub(crate) overrides: &'a [(String, toml::Value)],
    pub(crate) explicit_remote: bool,
    pub(crate) workload_identity: bool,
    pub(crate) custom_loader: bool,
    pub(crate) explicit_exec_server: bool,
}

impl crate::Cli {
    /// Verify both homes before selecting a config, credential store or server.
    pub(crate) fn validate_rex_resume_homes(
        &self,
        codex_home: &Path,
    ) -> std::io::Result<Option<RexHomes>> {
        let homes_mismatch = || {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Rex pane homes must match both CODEX_HOME and CODEX_AUTH_HOME and use --no-daemon. Reopen with the original Codex launcher.",
            )
        };
        let (codex, auth) = match (&self.rex_codex_home, &self.rex_codex_auth_home) {
            (None, None) => return Ok(None),
            (Some(codex), Some(auth)) => (codex, auth),
            _ => return Err(homes_mismatch()),
        };
        if !self.no_daemon
            || self.cloud.enabled
            || !is_exact_home(OsStr::new(codex), codex_home)
            || std::env::var_os("CODEX_HOME").as_deref() != Some(OsStr::new(codex))
            || std::env::var_os("CODEX_AUTH_HOME").as_deref() != Some(OsStr::new(auth))
        {
            return Err(homes_mismatch());
        }
        let auth_home = find_auth_home_for_path(codex_home)?;
        if !is_exact_home(OsStr::new(auth), auth_home.as_path()) {
            return Err(homes_mismatch());
        }
        Ok(Some(RexHomes {
            codex: codex.clone(),
            auth: auth.clone(),
        }))
    }

    /// Use the same canonical executable the CLI retained for daemon management.
    pub fn configure_terminal_resume(&mut self, token: Option<String>) {
        self.terminal_resume = token
            .filter(|_| crate::terminal_capabilities::can_report_program_resume())
            .and_then(|token| {
                let mut launch =
                    Launch::new(token, self.daemon_cli_executable.as_ref()?, self.no_daemon)?;
                launch.rex = terminal_info().name == TerminalName::Rex;
                Some(launch)
            });
    }

    pub(crate) fn prepare_terminal_resume(
        &mut self,
        context: StartupContext<'_>,
        rex_homes: Option<RexHomes>,
    ) {
        let Some(mut launch) = self.terminal_resume.take() else {
            return;
        };
        if let Some(homes) = rex_homes.filter(|_| launch.rex) {
            launch.rex_homes = Some(homes);
        } else if !launch.allows_default_home(
            context.codex_home,
            dirs::home_dir().as_deref(),
            std::env::var_os("CODEX_HOME")
                .filter(|path| !path.is_empty())
                .as_deref(),
            std::env::var_os("CODEX_AUTH_HOME")
                .filter(|path| !path.is_empty())
                .as_deref(),
        ) {
            return;
        }
        self.terminal_resume = self.eligible_terminal_launch(launch, &context);
    }

    fn eligible_terminal_launch(
        &self,
        mut launch: Launch,
        context: &StartupContext<'_>,
    ) -> Option<Launch> {
        let yolo = self.dangerously_bypass_approvals_and_sandbox;
        let read_only = !yolo
            && matches!(self.sandbox_mode, Some(SandboxModeCliArg::ReadOnly))
            && matches!(self.approval_policy, Some(ApprovalModeCliArg::Never));
        // These launch settings cannot be reconstructed by the reported command.
        if context.explicit_remote
            || context.workload_identity
            || context.custom_loader
            || context.explicit_exec_server
            || self.oss
            || self.config_profile_v2.is_some()
            || (!read_only && (self.sandbox_mode.is_some() || self.approval_policy.is_some()))
            || self.initial_approval_preset.is_some()
            || !self.add_dir.is_empty()
            || self.strict_config
            || self.bypass_hook_trust
        {
            return None;
        }

        if yolo || read_only || launch.rex_homes.is_some() {
            if !launch.rex {
                return None;
            }
            launch.rex_options = Some(RexOptions::new(
                yolo,
                read_only,
                self.web_search,
                self.model.as_deref(),
                context.overrides,
            )?);
        } else if self.web_search || !context.overrides.is_empty() {
            return None;
        }
        Some(launch)
    }
}

impl Launch {
    fn allows_default_home(
        &self,
        codex_home: &Path,
        user_home: Option<&Path>,
        codex_home_override: Option<&OsStr>,
        auth_home_override: Option<&OsStr>,
    ) -> bool {
        // An assignment visible only in this process cannot establish Rex's pane environment.
        auth_home_override.is_none()
            && (!self.rex || codex_home_override.is_none())
            && user_home.is_some_and(|home| uses_default_home(codex_home, home))
    }
}

fn is_exact_home(reported: &OsStr, resolved: &Path) -> bool {
    reported == resolved.as_os_str()
        && resolved.is_absolute()
        && reported
            .to_str()
            .is_some_and(|path| !path.chars().any(char::is_control))
}

/// Whether this client's latest accepted permission request on the thread, if any, kept Full
/// Access. A downgrade withdraws `--yolo` as soon as its request is accepted.
fn latest_accepted_is_full_access(app: &super::App, thread_id: ThreadId) -> bool {
    use super::config_persistence::Choice;
    app.threads
        .overview
        .accepted_permissions
        .get(&thread_id)
        .is_none_or(|record| {
            matches!(
                record.latest(),
                Choice::Complete(selection)
                    if selection.profile_id == BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS
                        && selection.approval_policy == Some(AskForApproval::Never)
            )
        })
}

fn uses_default_home(codex_home: &Path, user_home: &Path) -> bool {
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
    fn allows_installation(&self, exe: &Path, explicit_yolo: bool) -> Option<()> {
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
        // The user explicitly gave this launch full access. The terminal still
        // has to accept its YOLO flag and the selected native executable.
        if explicit_yolo {
            return Some(());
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
    probe: Option<Task<bool>>,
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
            let primary_grant = WriteAccess::for_session(&parent)?;
            if self.launch.is_yolo()
                && (primary_grant.local.is_some()
                    || !latest_accepted_is_full_access(app, parent.thread_id)
                    || primary_grant.server.profile != PermissionProfile::Disabled
                    || primary_grant.server.policy != AskForApproval::Never
                    || parent.approval_policy != AskForApproval::Never)
            {
                return None;
            }
            grants.push(primary_grant);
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
                let yolo = self.launch.is_yolo();
                Task::spawn(async move {
                    // A blank composer needs just one check. Once the first
                    // turn or rename arrives the writer may still be flushing.
                    let mut delay = Duration::from_millis(100);
                    loop {
                        if tokio::fs::metadata(&path)
                            .await
                            .is_ok_and(crate::app::is_saved_rollout)
                        {
                            return tokio::task::spawn_blocking(move || {
                                grants.iter().enumerate().all(|(index, grant)| {
                                    grant
                                        .allows_installation(
                                            executable.as_path(),
                                            yolo && index == 0,
                                        )
                                        .is_some()
                                })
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
                })
            });
        }
        let desired = session
            .filter(|_| self.eligible)
            .map(|s| (s.thread_id, &s.cwd));
        self.publish(desired, writer);
    }

    pub(super) async fn check_save(&mut self) -> Option<()> {
        self.eligible = Task::take(&mut self.probe).await?;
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
            let homes = self.launch.rex_homes.iter().flat_map(RexHomes::args);
            let options = self.launch.rex_options.iter().flat_map(RexOptions::args);
            for arg in ["resume", &id]
                .into_iter()
                .chain(flag)
                .chain(homes)
                .chain(options)
            {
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
