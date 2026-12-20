use crate::engine::ClaudeHooksEngine;
use crate::engine::CommandShell;
use crate::engine::ConfiguredHandler;
use crate::engine::ConfiguredHandlerKind;
use crate::engine::HandlerSourcePath;
use crate::engine::HookListEntry;
use crate::engine::command_runner::CommandHookRuntime;
use crate::engine::discovery::DiscoveryMode;
use crate::events::compact::PostCompactRequest;
use crate::events::compact::PreCompactOutcome;
use crate::events::compact::PreCompactRequest;
use crate::events::compact::StatelessHookOutcome;
use crate::events::interrupt::InterruptOutcome;
use crate::events::interrupt::InterruptRequest;
use crate::events::notification::NotificationOutcome;
use crate::events::notification::NotificationRequest;
use crate::events::permission_request::PermissionRequestOutcome;
use crate::events::permission_request::PermissionRequestRequest;
use crate::events::post_tool_use::PostToolUseOutcome;
use crate::events::post_tool_use::PostToolUseRequest;
use crate::events::pre_tool_use::PreToolUseOutcome;
use crate::events::pre_tool_use::PreToolUseRequest;
use crate::events::session_end::SessionEndOutcome;
use crate::events::session_end::SessionEndRequest;
use crate::events::session_start::SessionStartOutcome;
use crate::events::session_start::SessionStartRequest;
use crate::events::stop::StopOutcome;
use crate::events::stop::StopRequest;
use crate::events::user_prompt_submit::UserPromptSubmitOutcome;
use crate::events::user_prompt_submit::UserPromptSubmitRequest;
use crate::mcp::HookMcpExecutor;
use crate::types::Hook;
use crate::types::HookEvent;
use crate::types::HookPayload;
use crate::types::HookResponse;
use async_channel::Receiver;
use codex_config::ConfigLayerStack;
use codex_config::HookStateToml;
use codex_plugin::ExecutorPluginHookSource;
use codex_plugin::PluginHookSource;
use codex_protocol::ThreadId;
use codex_protocol::protocol::HookCompletedEvent;
use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::HookExecutionMode;
use codex_protocol::protocol::HookSource;
use codex_protocol::protocol::HookTrustStatus;
use codex_protocol::shell_environment::scrub_non_inheritable_env_vars;
use std::collections::HashMap;
use std::collections::HashSet;
use std::ffi::OsString;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;

#[derive(Default, Clone)]
pub struct HooksConfig {
    pub legacy_notify_argv: Option<Vec<String>>,
    pub feature_enabled: bool,
    pub managed_only: bool,
    pub bypass_hook_trust: bool,
    pub config_layer_stack: Option<ConfigLayerStack>,
    pub plugin_hook_sources: Vec<PluginHookSource>,
    pub plugin_hook_load_warnings: Vec<String>,
    pub shell_program: Option<String>,
    pub shell_args: Vec<String>,
}

impl HooksConfig {
    /// A local preference cannot disable managed hooks in an explicit session.
    pub fn validate_explicit_enablement(&self, required: Option<bool>) -> anyhow::Result<()> {
        if self.feature_enabled || required == Some(false) {
            return Ok(());
        }
        let discovered = crate::engine::discovery::discover_handlers(
            self.config_layer_stack.as_ref(),
            Vec::new(),
            Vec::new(),
            /*bypass_hook_trust*/ false,
            DiscoveryMode::ManagedOnly,
        );
        anyhow::ensure!(
            discovered.required_load_errors.is_empty()
                && discovered.managed_layer_errors.is_empty()
                && !discovered.hook_entries.iter().any(|hook| hook.is_managed),
            "explicit isolation cannot disable managed hooks"
        );
        Ok(())
    }

    pub async fn read_plugin_hook_states(&self) -> Option<HashMap<String, HookStateToml>> {
        if !self.feature_enabled || self.plugin_hook_sources.is_empty() {
            return None;
        }
        let stack = self.config_layer_stack.as_ref()?;
        let pinned = crate::hook_states_from_stack(Some(stack));
        crate::config_rules::read_plugin_hook_states(stack, &pinned).await
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HookListOutcome {
    pub hooks: Vec<HookListEntry>,
    pub warnings: Vec<String>,
}

#[derive(Clone)]
pub struct Hooks {
    // TODO: Once legacy `notify` is removed, capture this snapshot in `CommandHookRuntime::new`
    // and remove the environment plumbing from `Hooks` and `from_config`.
    environment: Arc<Vec<(OsString, OsString)>>,
    after_agent: Arc<[Hook]>,
    engine: ClaudeHooksEngine,
    plugin_hook_sources: Arc<[PluginHookSource]>,
    plugin_hook_load_warnings: Arc<[String]>,
    plugin_hook_states: Arc<HashMap<String, HookStateToml>>,
}

impl Hooks {
    /// Bind this session's hook runtime and output files to its thread, rejecting unloadable
    /// required managed hooks.
    pub fn new(
        config: HooksConfig,
        thread_id: ThreadId,
        mcp_executor: Arc<dyn HookMcpExecutor>,
    ) -> anyhow::Result<(Self, Receiver<codex_protocol::protocol::HookCompletedEvent>)> {
        let (result_sender, result_receiver) = async_channel::unbounded();
        let environment = Arc::new(std::env::vars_os().collect());
        let hooks = Self::from_config(
            config,
            /*plugin_hook_states*/ None,
            mcp_executor,
            Arc::clone(&environment),
            |shell| CommandHookRuntime::new(shell, environment, thread_id, result_sender),
        );
        crate::engine::discovery::ensure_required_hooks_loaded(
            hooks.engine.required_load_errors(),
        )?;
        Ok((hooks, result_receiver))
    }

    /// Preserve in-flight background hooks while applying a refreshed configuration.
    pub fn reconfigured(&self, config: HooksConfig) -> Self {
        self.reconfigured_with_plugin_hook_states(config, /*plugin_hook_states*/ None)
    }

    pub fn reconfigured_with_plugin_hook_states(
        &self,
        config: HooksConfig,
        plugin_hook_states: Option<HashMap<String, HookStateToml>>,
    ) -> Self {
        Self::from_config(
            config,
            plugin_hook_states,
            Arc::clone(&self.engine.mcp_executor),
            Arc::clone(&self.environment),
            |shell| self.engine.command_runtime.reconfigured(shell),
        )
    }

    pub fn matches_plugin_hooks(
        &self,
        config: &HooksConfig,
        plugin_hook_states: Option<&HashMap<String, HookStateToml>>,
    ) -> bool {
        self.plugin_hook_sources.as_ref() == config.plugin_hook_sources.as_slice()
            && self.plugin_hook_load_warnings.as_ref()
                == config.plugin_hook_load_warnings.as_slice()
            && plugin_hook_states.is_none_or(|states| states == self.plugin_hook_states.as_ref())
    }

    /// Returns whether this hook snapshot contains any admitted plugin handlers.
    pub fn has_admitted_plugin_hooks(&self) -> bool {
        self.engine
            .handlers
            .iter()
            .any(|handler| handler.source == HookSource::Plugin)
    }

    /// Returns plugin IDs whose admitted handlers pin a plugin root that is
    /// missing or not a real directory (e.g., deleted or replaced by a symlink).
    pub fn stale_plugin_ids(&self) -> HashSet<String> {
        let admitted_source_paths: HashSet<&Path> = self
            .engine
            .handlers
            .iter()
            .filter(|handler| handler.source == HookSource::Plugin)
            .filter_map(|handler| match &handler.source_path {
                HandlerSourcePath::Local(path) => Some(path.as_path()),
                HandlerSourcePath::Environment { .. }
                | HandlerSourcePath::ExecutorScoped { .. } => None,
            })
            .collect();
        if admitted_source_paths.is_empty() {
            return HashSet::new();
        }

        let mut root_is_dir: HashMap<&Path, bool> = HashMap::new();
        let mut stale = HashSet::new();
        for source in self.plugin_hook_sources.iter() {
            if !admitted_source_paths.contains(source.source_path.as_path()) {
                continue;
            }
            let is_dir = *root_is_dir
                .entry(source.plugin_root.as_path())
                .or_insert_with(|| {
                    std::fs::symlink_metadata(source.plugin_root.as_path())
                        .is_ok_and(|meta| meta.is_dir())
                });
            if !is_dir {
                stale.insert(source.plugin_id.as_key());
            }
        }
        stale
    }

    /// Re-resolves only `stale_plugin_ids` from `config` and `plugin_hook_states`,
    /// adopting a stale plugin's currently installed version only when its root
    /// is a real directory, discovery has no load/fingerprint errors, and every
    /// enabled hook in that version passes side-effect-free trust verification
    /// (preserving builtin-only behavior when the hooks feature is disabled).
    ///
    /// Stale plugins that were removed, failed fingerprinting/loading, have zero
    /// admitted handlers, or have any enabled untrusted/modified hook retain
    /// their original pinned handlers unchanged so execution fails closed.
    pub async fn resolve_stale_plugin_hooks(
        &self,
        stale_plugin_ids: &HashSet<String>,
        config: &HooksConfig,
        plugin_hook_states: Option<HashMap<String, HookStateToml>>,
        plugin_load_warning_ids: &HashSet<String>,
    ) -> Option<Self> {
        if stale_plugin_ids.is_empty() || config.managed_only {
            return None;
        }
        let feature_enabled = self.engine.enabled && config.feature_enabled;
        let mut sources_by_plugin: HashMap<String, Vec<PluginHookSource>> = HashMap::new();
        for source in &config.plugin_hook_sources {
            let plugin_id = source.plugin_id.as_key();
            if stale_plugin_ids.contains(&plugin_id) {
                sources_by_plugin
                    .entry(plugin_id)
                    .or_default()
                    .push(source.clone());
            }
        }
        if sources_by_plugin.is_empty() {
            return None;
        }

        let start_display_order = self
            .engine
            .hook_entries
            .iter()
            .map(|entry| entry.display_order)
            .chain(
                self.engine
                    .handlers
                    .iter()
                    .map(|handler| handler.display_order),
            )
            .max()
            .map_or(0, |order| order.saturating_add(1));
        let config_layer_stack = config.config_layer_stack.clone();
        let bypass_hook_trust = config.bypass_hook_trust;
        let plugin_load_warning_ids = plugin_load_warning_ids.clone();
        let evaluation_states = plugin_hook_states.clone();
        let candidates = tokio::task::spawn_blocking(move || {
            let mut next_display_order = start_display_order;
            let mut resolved = Vec::new();
            let mut plugin_ids: Vec<String> = sources_by_plugin.keys().cloned().collect();
            plugin_ids.sort();
            for plugin_id in plugin_ids {
                if plugin_load_warning_ids.contains(&plugin_id) {
                    continue;
                }
                let Some(sources) = sources_by_plugin.remove(&plugin_id) else {
                    continue;
                };
                if sources.is_empty()
                    || !sources.iter().all(|source| {
                        std::fs::symlink_metadata(source.plugin_root.as_path())
                            .is_ok_and(|meta| meta.is_dir())
                    })
                {
                    continue;
                }
                let mut discovered = crate::engine::discovery::discover_plugin_hooks_verified(
                    config_layer_stack.as_ref(),
                    sources.clone(),
                    bypass_hook_trust,
                    evaluation_states.as_ref(),
                    next_display_order,
                );
                if feature_enabled && !discovered.required_load_errors.is_empty() {
                    continue;
                }
                if !feature_enabled {
                    discovered.handlers.retain(|handler| handler.builtin);
                    discovered.hook_entries.clear();
                    discovered.warnings.clear();
                    if discovered.handlers.is_empty() {
                        continue;
                    }
                } else {
                    let has_untrusted_enabled = discovered.hook_entries.iter().any(|entry| {
                        entry.enabled
                            && !entry.builtin
                            && !bypass_hook_trust
                            && !matches!(
                                entry.trust_status,
                                HookTrustStatus::Managed | HookTrustStatus::Trusted
                            )
                    });
                    if has_untrusted_enabled || discovered.handlers.is_empty() {
                        continue;
                    }
                }
                next_display_order = discovered
                    .hook_entries
                    .iter()
                    .map(|entry| entry.display_order)
                    .chain(
                        discovered
                            .handlers
                            .iter()
                            .map(|handler| handler.display_order),
                    )
                    .max()
                    .map_or(next_display_order, |order| order.saturating_add(1));
                resolved.push((
                    plugin_id,
                    sources,
                    discovered.handlers,
                    discovered.hook_entries,
                ));
            }
            resolved
        })
        .await
        .ok()?;

        if candidates.is_empty() {
            return None;
        }

        let resolved_ids: HashSet<&str> = candidates
            .iter()
            .map(|(plugin_id, _, _, _)| plugin_id.as_str())
            .collect();
        let old_source_paths: HashSet<&Path> = self
            .plugin_hook_sources
            .iter()
            .filter(|source| resolved_ids.contains(source.plugin_id.as_key().as_str()))
            .map(|source| source.source_path.as_path())
            .collect();
        let old_entry_keys: Vec<String> = self
            .engine
            .hook_entries
            .iter()
            .filter(|entry| {
                entry
                    .plugin_id
                    .as_deref()
                    .is_some_and(|id| resolved_ids.contains(id))
            })
            .map(|entry| entry.key.clone())
            .collect();

        let mut updated = self.clone();
        {
            let handlers = Arc::make_mut(&mut updated.engine.handlers);
            handlers.retain(|handler| {
                if handler.source != HookSource::Plugin {
                    return true;
                }
                match &handler.source_path {
                    HandlerSourcePath::Local(path) => !old_source_paths.contains(path.as_path()),
                    HandlerSourcePath::Environment { .. }
                    | HandlerSourcePath::ExecutorScoped { .. } => true,
                }
            });
            for (_, _, new_handlers, _) in &candidates {
                handlers.extend(new_handlers.iter().cloned());
            }
        }
        if feature_enabled {
            let hook_entries = Arc::make_mut(&mut updated.engine.hook_entries);
            hook_entries.retain(|entry| {
                !entry
                    .plugin_id
                    .as_deref()
                    .is_some_and(|id| resolved_ids.contains(id))
            });
            for (_, _, _, new_entries) in &candidates {
                hook_entries.extend(new_entries.iter().cloned());
            }
        } else {
            Arc::make_mut(&mut updated.engine.hook_entries).clear();
        }
        {
            let mut sources: Vec<PluginHookSource> = updated
                .plugin_hook_sources
                .iter()
                .filter(|source| !resolved_ids.contains(source.plugin_id.as_key().as_str()))
                .cloned()
                .collect();
            for (_, new_sources, _, _) in &candidates {
                sources.extend(new_sources.iter().cloned());
            }
            updated.plugin_hook_sources = sources.into();
        }
        if feature_enabled {
            let effective_states = plugin_hook_states.unwrap_or_else(|| {
                crate::hook_states_from_stack(config.config_layer_stack.as_ref())
            });
            let mut next_states = (*updated.plugin_hook_states).clone();
            for key in old_entry_keys {
                next_states.remove(&key);
            }
            for (_, _, _, new_entries) in &candidates {
                for entry in new_entries {
                    if let Some(state) = effective_states.get(&entry.key) {
                        next_states.insert(entry.key.clone(), state.clone());
                    } else {
                        next_states.remove(&entry.key);
                    }
                }
            }
            updated.plugin_hook_states = Arc::new(next_states);
        }
        Some(updated)
    }

    /// Adds only owner-admitted requirements hooks; execution remains scoped to their environment.
    pub fn with_environment_hooks(
        &self,
        sources: Vec<crate::EnvironmentHookSource>,
        executor: Arc<dyn crate::HookEnvironmentExecutor>,
    ) -> Self {
        let discovered = self.discover_environment_hooks(sources);
        let mut hooks = self.clone();
        hooks.engine.command_runtime.environment_executor = Some(executor);
        if !discovered.handlers.is_empty() {
            Arc::make_mut(&mut hooks.engine.handlers).extend(discovered.handlers);
        }
        if !discovered.warnings.is_empty() {
            let mut warnings = hooks.engine.warnings.to_vec();
            warnings.extend(discovered.warnings);
            hooks.engine.warnings = warnings.into();
        }
        hooks
    }

    /// List this session's declarations, including hooks that are disabled or not yet trusted.
    pub fn list_with_environment_hooks(
        &self,
        sources: Vec<crate::EnvironmentHookSource>,
    ) -> HookListOutcome {
        let discovered = self.discover_environment_hooks(sources);
        let mut hooks = self.engine.hook_entries.as_ref().clone();
        hooks.extend(discovered.hook_entries);
        let mut warnings = self.engine.warnings.to_vec();
        warnings.extend(discovered.warnings);
        HookListOutcome { hooks, warnings }
    }

    fn discover_environment_hooks(
        &self,
        sources: Vec<crate::EnvironmentHookSource>,
    ) -> crate::engine::discovery::DiscoveryResult {
        if !self.engine.enabled {
            return crate::engine::discovery::DiscoveryResult::default();
        }
        let display_order = self
            .engine
            .hook_entries
            .last()
            .map_or(0, |entry| entry.display_order.saturating_add(1));
        crate::engine::discovery::discover_environment_hooks(sources, display_order)
    }

    pub fn with_executor_hooks(&self, executor_hooks: Vec<ExecutorPluginHookSource>) -> Self {
        let mut hooks = self.clone();
        hooks.engine.set_executor_hooks(executor_hooks);
        hooks
    }

    /// Without a fixed catalog, any managed tool matcher could apply.
    pub fn validate_explicit_session(&self, tool_names: Option<&[&str]>) -> anyhow::Result<()> {
        crate::engine::discovery::ensure_required_hooks_loaded(&self.engine.managed_layer_errors)?;
        for handler in self.engine.handlers.iter() {
            if !matches!(handler.kind, ConfiguredHandlerKind::McpTool { .. }) {
                continue;
            }
            let matches = |input| {
                crate::events::common::matches_matcher(handler.matcher.as_ref(), Some(input))
            };
            let applies = match handler.event_name {
                HookEventName::PreToolUse
                | HookEventName::PostToolUse
                | HookEventName::PermissionRequest => {
                    tool_names.is_none_or(|names| names.iter().copied().any(matches))
                }
                HookEventName::SessionStart => matches("startup") || matches("compact"),
                HookEventName::SubagentStart | HookEventName::SubagentStop => false,
                _ => true,
            };
            anyhow::ensure!(!applies, "explicit isolation cannot run a managed MCP hook");
        }
        Ok(())
    }

    pub fn for_memory_consolidation(&self, executor_hooks: Vec<ExecutorPluginHookSource>) -> Self {
        let mut hooks = self.with_executor_hooks(executor_hooks);
        Arc::make_mut(&mut hooks.engine.handlers)
            .retain(ConfiguredHandler::runs_for_memory_consolidation);
        hooks
    }

    fn from_config(
        mut config: HooksConfig,
        plugin_hook_states: Option<HashMap<String, HookStateToml>>,
        mcp_executor: Arc<dyn HookMcpExecutor>,
        environment: Arc<Vec<(OsString, OsString)>>,
        build_runtime: impl FnOnce(CommandShell) -> CommandHookRuntime,
    ) -> Self {
        let command_runtime = build_runtime(CommandShell {
            program: config.shell_program.take().unwrap_or_default(),
            args: std::mem::take(&mut config.shell_args),
        });
        let engine = ClaudeHooksEngine::from_config(
            &config,
            plugin_hook_states.as_ref(),
            command_runtime,
            mcp_executor,
        );
        let after_agent = config
            .legacy_notify_argv
            .filter(|argv| !config.managed_only && !argv.is_empty() && !argv[0].is_empty())
            .map(|argv| crate::legacy_notify::notify_hook(argv, Arc::clone(&environment)))
            .into_iter()
            .collect();
        Self {
            environment,
            after_agent,
            engine,
            plugin_hook_sources: config.plugin_hook_sources.into(),
            plugin_hook_load_warnings: config.plugin_hook_load_warnings.into(),
            plugin_hook_states: Arc::new(plugin_hook_states.unwrap_or_else(|| {
                crate::hook_states_from_stack(config.config_layer_stack.as_ref())
            })),
        }
    }

    /// Abort and join outstanding async hooks during session shutdown.
    pub async fn shutdown(&self) {
        self.engine.command_runtime.shutdown().await;
    }

    /// Wait for every async hook that had been scheduled before this call.
    pub async fn wait_for_async_hooks(&self) {
        self.engine.command_runtime.wait_for_async_hooks().await;
    }

    pub fn startup_warnings(&self) -> &[String] {
        self.engine.warnings()
    }

    fn hooks_for_event(&self, hook_event: &HookEvent) -> &[Hook] {
        match hook_event {
            HookEvent::AfterAgent { .. } => &self.after_agent,
        }
    }

    pub async fn dispatch(&self, hook_payload: HookPayload) -> Vec<HookResponse> {
        let hooks = self.hooks_for_event(&hook_payload.hook_event);
        let mut outcomes = Vec::with_capacity(hooks.len());
        for hook in hooks {
            let outcome = hook.execute(&hook_payload).await;
            let should_abort_operation = outcome.result.should_abort_operation();
            outcomes.push(outcome);
            if should_abort_operation {
                break;
            }
        }

        outcomes
    }

    pub fn preview_session_start(
        &self,
        request: &SessionStartRequest,
    ) -> Vec<codex_protocol::protocol::HookRunSummary> {
        self.engine.preview_session_start(request)
    }

    pub fn preview_pre_tool_use(
        &self,
        request: &PreToolUseRequest,
    ) -> Vec<codex_protocol::protocol::HookRunSummary> {
        self.engine.preview_pre_tool_use(request)
    }

    pub fn preview_permission_request(
        &self,
        request: &PermissionRequestRequest,
    ) -> Vec<codex_protocol::protocol::HookRunSummary> {
        self.engine.preview_permission_request(request)
    }

    pub fn preview_notification(
        &self,
        request: &NotificationRequest,
    ) -> Vec<codex_protocol::protocol::HookRunSummary> {
        self.engine.preview_notification(request)
    }

    /// Maximum configured timeout among PermissionRequest hooks.
    ///
    /// Matching handlers run concurrently, so their aggregate timeout is bounded by this maximum.
    pub fn max_permission_request_timeout(&self) -> Duration {
        self.engine.max_permission_request_timeout()
    }

    /// Check the same names used by PostToolUse before preparing a large tool response.
    pub fn has_post_tool_use_match(&self, name: &str, aliases: &[String]) -> bool {
        let inputs = crate::events::common::matcher_inputs(name, aliases);
        crate::engine::dispatcher::matching_handlers(
            &self.engine.handlers,
            HookEventName::PostToolUse,
            &inputs,
        )
        .next()
        .is_some()
    }

    /// Whether any matching PreToolUse handler can block or rewrite a call.
    pub fn has_blocking_pre_tool_use(&self, names: &[&str]) -> bool {
        crate::engine::dispatcher::matching_handlers(
            &self.engine.handlers,
            HookEventName::PreToolUse,
            names,
        )
        .any(ConfiguredHandler::can_apply_control_effects)
    }

    pub fn preview_post_tool_use(
        &self,
        request: &PostToolUseRequest,
    ) -> Vec<codex_protocol::protocol::HookRunSummary> {
        self.engine.preview_post_tool_use(request)
    }

    pub async fn run_session_start(
        &self,
        request: SessionStartRequest,
        turn_id: Option<String>,
    ) -> SessionStartOutcome {
        self.engine.run_session_start(request, turn_id).await
    }

    pub async fn run_pre_tool_use(&self, request: PreToolUseRequest) -> PreToolUseOutcome {
        self.engine.run_pre_tool_use(request).await
    }

    pub async fn run_permission_request_policy(
        &self,
        request: PermissionRequestRequest,
    ) -> PermissionRequestOutcome {
        self.engine.run_permission_request_policy(request).await
    }

    /// Compatibility alias for synchronous PermissionRequest policy evaluation.
    /// Human-wait observers require an explicit `run_permission_request_observers` call.
    pub async fn run_permission_request(
        &self,
        request: PermissionRequestRequest,
    ) -> PermissionRequestOutcome {
        self.run_permission_request_policy(request).await
    }

    pub async fn run_permission_request_observers(
        &self,
        request: PermissionRequestRequest,
    ) -> PermissionRequestOutcome {
        self.engine.run_permission_request_observers(request).await
    }

    pub async fn run_notification(&self, request: NotificationRequest) -> NotificationOutcome {
        self.engine.run_notification(request).await
    }

    pub async fn run_post_tool_use(&self, request: PostToolUseRequest) -> PostToolUseOutcome {
        self.engine.run_post_tool_use(request).await
    }

    pub fn preview_pre_compact(
        &self,
        request: &PreCompactRequest,
    ) -> Vec<codex_protocol::protocol::HookRunSummary> {
        self.engine.preview_pre_compact(request)
    }

    pub async fn run_pre_compact(&self, request: PreCompactRequest) -> PreCompactOutcome {
        self.engine.run_pre_compact(request).await
    }

    pub fn preview_post_compact(
        &self,
        request: &PostCompactRequest,
    ) -> Vec<codex_protocol::protocol::HookRunSummary> {
        self.engine.preview_post_compact(request)
    }

    pub async fn run_post_compact(&self, request: PostCompactRequest) -> StatelessHookOutcome {
        self.engine.run_post_compact(request).await
    }

    pub fn preview_user_prompt_submit(
        &self,
        request: &UserPromptSubmitRequest,
    ) -> Vec<codex_protocol::protocol::HookRunSummary> {
        self.engine.preview_user_prompt_submit(request)
    }

    pub async fn run_user_prompt_submit(
        &self,
        request: UserPromptSubmitRequest,
    ) -> UserPromptSubmitOutcome {
        self.engine.run_user_prompt_submit(request).await
    }

    pub fn preview_stop(
        &self,
        request: &StopRequest,
    ) -> Vec<codex_protocol::protocol::HookRunSummary> {
        self.engine.preview_stop(request)
    }

    pub async fn run_stop(&self, request: StopRequest) -> StopOutcome {
        self.engine.run_stop(request).await
    }

    pub fn preview_session_end(&self) -> Vec<codex_protocol::protocol::HookRunSummary> {
        self.engine.preview_session_end()
    }

    pub async fn run_session_end(&self, request: SessionEndRequest) -> SessionEndOutcome {
        self.engine.run_session_end(request).await
    }

    pub fn preview_interrupt(&self) -> Vec<codex_protocol::protocol::HookRunSummary> {
        self.engine.preview_interrupt()
    }

    pub async fn run_interrupt(&self, request: InterruptRequest) -> InterruptOutcome {
        self.engine.run_interrupt(request).await
    }

    /// None if unconfigured; Sync if any handler must finish before continuing.
    pub fn execution_mode_for_event(&self, event: HookEventName) -> Option<HookExecutionMode> {
        self.engine
            .handlers
            .iter()
            .filter(|handler| handler.event_name == event)
            .map(ConfiguredHandler::execution_mode)
            .min_by_key(|mode| matches!(mode, HookExecutionMode::Async))
    }

    /// Includes queued hooks and hooks that have not yet published their results.
    pub fn has_pending_async_tasks(&self) -> bool {
        self.engine.command_runtime.has_pending_tasks()
    }

    /// Run a hook task independently of the turn, but abort and join it at session shutdown.
    pub fn schedule_async_task(&self, task: impl Future<Output = ()> + Send + 'static) {
        self.engine.command_runtime.schedule_async_task(task);
    }

    pub fn preview_model_request(
        &self,
        request: &crate::ModelRequestHookInput,
    ) -> Vec<codex_protocol::protocol::HookRunSummary> {
        crate::events::model_request::preview(&self.engine.handlers, request)
    }

    pub async fn run_model_request(
        &self,
        request: crate::ModelRequestHookInput,
        on_completed: impl FnMut(&HookCompletedEvent) + Send,
    ) -> (
        Vec<codex_protocol::protocol::HookCompletedEvent>,
        crate::ModelRequestHookOutcome,
    ) {
        crate::events::model_request::run(&self.engine, request, on_completed).await
    }
}

pub fn list_hooks(config: HooksConfig) -> HookListOutcome {
    if !config.feature_enabled {
        return HookListOutcome::default();
    }

    let discovered = crate::engine::discovery::discover_handlers(
        config.config_layer_stack.as_ref(),
        config.plugin_hook_sources,
        config.plugin_hook_load_warnings,
        config.bypass_hook_trust,
        if config.managed_only {
            DiscoveryMode::ManagedOnly
        } else {
            DiscoveryMode::Listing
        },
    );
    HookListOutcome {
        hooks: discovered.hook_entries,
        warnings: discovered.warnings,
    }
}

// TODO: Remove this legacy-notify-only command builder when `notify` support is removed.
pub(crate) fn command_from_argv(
    argv: &[String],
    environment: impl IntoIterator<Item = (OsString, OsString)>,
) -> Option<Command> {
    let (program, args) = argv.split_first()?;
    if program.is_empty() {
        return None;
    }
    let mut command = Command::from(codex_utils_process::background_command(program));
    command.args(args);
    command.env_clear();
    command.envs(environment);
    scrub_non_inheritable_env_vars(command.as_std_mut());
    Some(command)
}
