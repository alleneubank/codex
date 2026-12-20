mod executor;
pub(crate) mod sampling;

pub(crate) use executor::prepare_executor_hook_sources;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use codex_analytics::CompactionTrigger;
use codex_analytics::HookRunFact;
use codex_analytics::build_track_events_context;
use codex_hooks::Hooks;
use codex_hooks::InterruptRequest;
use codex_hooks::NotificationRequest;
use codex_hooks::NotificationType;
use codex_hooks::PermissionRequestDecision;
use codex_hooks::PermissionRequestOutcome;
use codex_hooks::PermissionRequestRequest;
use codex_hooks::PostToolUseOutcome;
use codex_hooks::PostToolUseRequest;
use codex_hooks::PreToolUseOutcome;
use codex_hooks::PreToolUseRequest;
use codex_hooks::SessionStartOutcome;
use codex_hooks::StartHookTarget;
use codex_hooks::StopHookTarget;
use codex_hooks::StopOutcome;
use codex_hooks::SubagentHookContext;
use codex_hooks::UserPromptSubmitOutcome;
use codex_hooks::UserPromptSubmitRequest;
use codex_hooks::hook_execution_mode_label;
use codex_hooks::hook_handler_type_label;
use codex_otel::HOOK_RUN_DURATION_METRIC;
use codex_otel::HOOK_RUN_METRIC;
use codex_otel::SessionTelemetry;
use codex_protocol::SessionId;
use codex_protocol::items::FunctionCallOutputItem;
use codex_protocol::items::TurnItem;
use codex_protocol::models::ContentItem;
use codex_protocol::models::ResponseItem;
use codex_protocol::openai_models::ModelInfo;
use codex_protocol::protocol::AskForApproval;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::Event;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::HookCompletedEvent;
use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::HookExecutionMode;
use codex_protocol::protocol::HookHandlerType;
use codex_protocol::protocol::HookOutputEntryKind;
use codex_protocol::protocol::HookRunStatus;
use codex_protocol::protocol::HookRunSummary;
use codex_protocol::protocol::HookSource;
use codex_protocol::protocol::HookStartedEvent;
use codex_protocol::protocol::InternalSessionSource;
use codex_protocol::protocol::SessionSource;
use codex_protocol::protocol::SubAgentSource;
use codex_protocol::protocol::WarningEvent;
use codex_rollout::state_db;
use codex_thread_store::PersistContext;
use codex_thread_store::ReadThreadParams;
use codex_user_input::ResolvedUserInput;
use codex_utils_absolute_path::AbsolutePathBuf;
use serde_json::Map;
use serde_json::Value;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use tracing::instrument;

use crate::context::ContextualUserFragment;
use crate::context::HookAdditionalContext;
use crate::environment_selection::TurnEnvironmentSnapshot;
use crate::event_mapping::is_contextual_user_message_content;
use crate::event_mapping::user_input_parts;
use crate::guardian::GuardianReviewContext;
use crate::hook_environment_executor::attach_environment_hooks;
use crate::hook_environment_executor::with_environment_hooks_for_dispatch;
use crate::hook_environment_executor::with_tool_environment_hooks_for_dispatch;
use crate::session::InputOrigin;
use crate::session::TurnInput;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use crate::state::TurnState;
use crate::tools::hook_names::HookToolName;
use crate::tools::registry::PostToolUsePayload;
use crate::tools::registry::PreToolUsePayload;
use crate::tools::sandboxing::PermissionRequestPayload;
use crate::turn_metadata::ExecutionMetadata;

pub(crate) struct HookRuntimeOutcome {
    pub should_stop: bool,
    pub additional_contexts: Vec<codex_hooks::HookContext>,
}

pub(crate) enum PreToolUseHookResult {
    Continue { updated_input: Option<Value> },
    Blocked(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PreToolUseContextPolicy {
    Publish,
    RecordedReview,
}

/// Keeps an exposed user-attention request paired with exactly one completion notification.
///
/// The hook work runs in owned tasks so cancelling the request future cannot cancel an already
/// exposed lifecycle event. Dropping the guard chains completion after any in-flight open hook.
pub(crate) struct NotificationLifecycle {
    session: Arc<Session>,
    context: NotificationHookContext,
    completion_type: Option<NotificationType>,
    open_task: Option<tokio::task::JoinHandle<()>>,
}

impl NotificationLifecycle {
    pub(crate) async fn complete(mut self) {
        self.wait_for_open().await;
        let Some(completion_type) = self.completion_type.take() else {
            return;
        };
        let session = Arc::clone(&self.session);
        let context = self.context.clone();
        let completion_task = tokio::spawn(async move {
            run_notification_hook_with_context(&session, context, completion_type).await;
        });
        if let Err(error) = completion_task.await {
            tracing::warn!(%error, "notification completion task failed");
        }
    }

    async fn wait_for_open(&mut self) {
        if let Some(open_task) = self.open_task.as_mut()
            && let Err(error) = open_task.await
        {
            tracing::warn!(%error, "notification open task failed");
        }
        self.open_task = None;
    }
}

impl Drop for NotificationLifecycle {
    fn drop(&mut self) {
        let Some(completion_type) = self.completion_type.take() else {
            return;
        };
        let Some(runtime) = tokio::runtime::Handle::try_current().ok() else {
            tracing::warn!("notification lifecycle dropped outside a Tokio runtime");
            return;
        };
        let session = Arc::clone(&self.session);
        let context = self.context.clone();
        let open_task = self.open_task.take();
        runtime.spawn(async move {
            if let Some(open_task) = open_task
                && let Err(error) = open_task.await
            {
                tracing::warn!(%error, "notification open task failed");
            }
            run_notification_hook_with_context(&session, context, completion_type).await;
        });
    }
}

pub(crate) async fn begin_notification_lifecycle(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    open_type: NotificationType,
    completion_type: NotificationType,
) -> NotificationLifecycle {
    let context = NotificationHookContext::capture(sess, turn_context).await;
    begin_notification_lifecycle_with_context(sess, context, open_type, completion_type).await
}

pub(crate) async fn begin_notification_lifecycle_with_context(
    sess: &Arc<Session>,
    context: NotificationHookContext,
    open_type: NotificationType,
    completion_type: NotificationType,
) -> NotificationLifecycle {
    // A question with no observers (and no stale plugin roots that could refresh into one)
    // must close synchronously when its reply is dropped. Establish lifecycle ownership
    // before any cancellable refresh so cancelling a visible request cannot lose notifications.
    if context.hooks.stale_plugin_ids().is_empty()
        && context
            .hooks_without_refresh(sess)
            .execution_mode_for_event(HookEventName::Notification)
            .is_none()
    {
        return NotificationLifecycle {
            session: Arc::clone(sess),
            context,
            completion_type: None,
            open_task: None,
        };
    }
    let session = Arc::clone(sess);
    let open_context = context.clone();
    let open_task = tokio::spawn(async move {
        run_notification_hook_with_context(&session, open_context, open_type).await;
    });
    let mut lifecycle = NotificationLifecycle {
        session: Arc::clone(sess),
        context,
        completion_type: Some(completion_type),
        open_task: Some(open_task),
    };
    lifecycle.wait_for_open().await;
    lifecycle
}

pub(crate) async fn run_notification_hook(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    notification_type: NotificationType,
) {
    let context = NotificationHookContext::capture(sess, turn_context).await;
    run_notification_hook_with_context(sess, context, notification_type).await;
}

#[derive(Clone)]
pub(crate) struct NotificationHookContext {
    pub(crate) turn_id: String,
    hooks: Arc<Hooks>,
    turn_context: Arc<TurnContext>,
    environments: TurnEnvironmentSnapshot,
    cwd: AbsolutePathBuf,
    model: String,
    permission_mode: String,
    originator: String,
    session_telemetry: SessionTelemetry,
    memories_disabled_on_external_context: bool,
}

impl NotificationHookContext {
    fn hooks_without_refresh(&self, sess: &Arc<Session>) -> Hooks {
        attach_environment_hooks(
            &self.hooks,
            sess,
            &self.turn_context,
            &self.environments,
            &[],
            /*tool_cwd*/ None,
        )
    }

    async fn dispatch_hooks(&self, sess: &Arc<Session>) -> Hooks {
        let hooks = sess
            .resolve_hooks_for_snapshot(
                Some(&self.hooks),
                Some(&self.turn_context.disabled_plugin_ids),
            )
            .await;
        attach_environment_hooks(
            &hooks,
            sess,
            &self.turn_context,
            &self.environments,
            &[],
            /*tool_cwd*/ None,
        )
    }

    pub(crate) async fn capture(sess: &Arc<Session>, turn_context: &Arc<TurnContext>) -> Self {
        Self {
            turn_id: turn_context.sub_id.clone(),
            // Session stores this context between turns. Attach an executor only while dispatching,
            // because the executor owns the session for the lifetime of its asynchronous hooks.
            hooks: sess.hooks(),
            turn_context: Arc::clone(turn_context),
            environments: turn_context.initial_environments.refresh_readiness(),
            cwd: tool_hook_cwd(&turn_context.initial_environments, turn_context),
            model: turn_context.model_info().slug.clone(),
            permission_mode: hook_permission_mode(turn_context.approval_policy()),
            originator: turn_context.originator.clone(),
            session_telemetry: turn_context.session_telemetry.clone(),
            memories_disabled_on_external_context: turn_context
                .config
                .memories
                .disable_on_external_context,
        }
    }
}

async fn run_notification_hook_with_context(
    sess: &Arc<Session>,
    context: NotificationHookContext,
    notification_type: NotificationType,
) {
    let request = NotificationRequest {
        session_id: sess.session_id().into(),
        turn_id: context.turn_id.clone(),
        cwd: context.cwd.clone(),
        transcript_path: sess.hook_transcript_path().await,
        model: context.model.clone(),
        permission_mode: context.permission_mode.clone(),
        notification_type,
    };
    let hooks = context.dispatch_hooks(sess).await;
    emit_hook_started_events_for_turn_id(
        sess,
        &context.turn_id,
        hooks.preview_notification(&request),
    )
    .await;
    let outcome = hooks.run_notification(request).await;
    emit_hook_completed_events_for_turn_id(sess, &context, outcome.hook_events).await;
}

async fn emit_hook_started_events_for_turn_id(
    sess: &Arc<Session>,
    turn_id: &str,
    preview_runs: Vec<HookRunSummary>,
) {
    for run in preview_runs
        .into_iter()
        .filter(|run| run.execution_mode == HookExecutionMode::Sync)
    {
        sess.send_event_raw(Event {
            id: turn_id.to_string(),
            msg: EventMsg::HookStarted(HookStartedEvent {
                turn_id: Some(turn_id.to_string()),
                run,
            }),
        })
        .await;
    }
}

async fn emit_hook_completed_events_for_turn_id(
    sess: &Arc<Session>,
    context: &NotificationHookContext,
    completed_events: Vec<HookCompletedEvent>,
) {
    if context.memories_disabled_on_external_context
        && completed_events.iter().any(|completed| {
            completed.run.handler_type == HookHandlerType::McpTool
                && matches!(
                    completed.run.status,
                    HookRunStatus::Completed | HookRunStatus::Blocked | HookRunStatus::Stopped
                )
        })
    {
        state_db::mark_thread_memory_mode_polluted(
            sess.services.state_db.as_deref(),
            sess.thread_id,
            "mcp_tool_hook",
        )
        .await;
    }

    for completed in completed_events {
        let tags = hook_run_metric_tags(&completed.run);
        context
            .session_telemetry
            .counter(HOOK_RUN_METRIC, /*inc*/ 1, &tags);
        if let Some(duration_ms) = completed.run.duration_ms
            && let Ok(duration_ms) = u64::try_from(duration_ms)
        {
            context.session_telemetry.record_duration(
                HOOK_RUN_DURATION_METRIC,
                Duration::from_millis(duration_ms),
                &tags,
            );
        }
        let tracking = build_track_events_context(
            context.model.clone(),
            sess.thread_id.to_string(),
            context.turn_id.clone(),
            context.originator.clone(),
            /*turn_metadata*/ None,
        );
        sess.services.analytics_events_client.track_hook_run(
            tracking,
            HookRunFact {
                event_name: completed.run.event_name,
                hook_source: completed.run.source,
                handler_type: completed.run.handler_type,
                execution_mode: completed.run.execution_mode,
                status: completed.run.status,
            },
        );
        if completed.run.execution_mode == HookExecutionMode::Sync {
            sess.send_event_raw(Event {
                id: context.turn_id.clone(),
                msg: EventMsg::HookCompleted(completed),
            })
            .await;
        }
    }
}

struct ContextInjectingHookOutcome {
    hook_events: Vec<HookCompletedEvent>,
    outcome: HookRuntimeOutcome,
}

impl From<SessionStartOutcome> for ContextInjectingHookOutcome {
    fn from(value: SessionStartOutcome) -> Self {
        let SessionStartOutcome {
            hook_events,
            should_stop,
            stop_reason: _,
            additional_contexts,
        } = value;
        Self {
            hook_events,
            outcome: HookRuntimeOutcome {
                should_stop,
                additional_contexts,
            },
        }
    }
}

impl From<UserPromptSubmitOutcome> for ContextInjectingHookOutcome {
    fn from(value: UserPromptSubmitOutcome) -> Self {
        let UserPromptSubmitOutcome {
            hook_events,
            should_stop,
            stop_reason: _,
            additional_contexts,
        } = value;
        Self {
            hook_events,
            outcome: HookRuntimeOutcome {
                should_stop,
                additional_contexts,
            },
        }
    }
}

#[instrument(level = "trace", skip_all)]
pub(crate) async fn run_pending_session_start_hooks(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    cancellation_token: &CancellationToken,
) -> bool {
    while let Some(session_start_source) = sess.pending_session_start_source().await {
        // Spawned subagents can start fresh or fork their parent's history, so both
        // sources dispatch SubagentStart. Internal/system subagents skip start hooks.
        let subagent = lifecycle_subagent_hook_context(sess, turn_context);
        let target = match (&turn_context.session_source, subagent) {
            (_, Some(context))
                if matches!(
                    session_start_source,
                    codex_hooks::SessionStartSource::Startup
                        | codex_hooks::SessionStartSource::Fork
                ) =>
            {
                StartHookTarget::SubagentStart {
                    turn_id: turn_context.sub_id.clone(),
                    agent_id: context.agent_id,
                    agent_type: context.agent_type,
                }
            }
            (_, Some(_)) | (SessionSource::SubAgent(_), None) => {
                sess.take_pending_session_start_source().await;
                return false;
            }
            (_, None) => StartHookTarget::SessionStart {
                source: session_start_source,
            },
        };
        let request = codex_hooks::SessionStartRequest {
            session_id: sess.session_id().into(),
            #[allow(deprecated)]
            cwd: turn_context.cwd.clone(),
            transcript_path: sess.hook_transcript_path().await,
            model: turn_context.model_info().slug.clone(),
            permission_mode: hook_permission_mode(turn_context.approval_policy()),
            target,
        };
        let hooks = with_environment_hooks_for_dispatch(
            sess,
            turn_context,
            &turn_context.initial_environments.refresh_readiness(),
        )
        .await;
        let preview_runs = hooks.preview_session_start(&request);
        if cancellation_token.is_cancelled()
            && preview_runs
                .iter()
                .any(|run| run.execution_mode == HookExecutionMode::Sync)
        {
            return true;
        }
        // Only the running turn consumes sources. Keep this one queued until
        // its outcome is handled so forced teardown cannot skip a blocking hook.
        let should_stop = run_context_injecting_hook(
            sess,
            turn_context,
            preview_runs,
            hooks.run_session_start(request, Some(turn_context.sub_id.clone())),
        )
        .await
        .record_additional_contexts(sess, turn_context)
        .await;
        sess.take_pending_session_start_source().await;
        if should_stop {
            return true;
        }
    }

    false
}

/// Runs matching `PreToolUse` hooks before a tool executes.
///
/// `tool_name` is the canonical name serialized to hook stdin. Matcher aliases
/// are internal compatibility names used only for selecting configured hook
/// handlers.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_pre_tool_use_hooks(
    sess: &Arc<Session>,
    step_context: &StepContext,
    tool_use_id: &str,
    parent_tool_use_id: Option<&str>,
    payload: &PreToolUsePayload,
    tool_cwd: Option<codex_utils_path_uri::PathUri>,
    target_environments: &[&str],
    context_policy: PreToolUseContextPolicy,
) -> PreToolUseHookResult {
    let PreToolUsePayload {
        tool_name,
        tool_input,
    } = payload;
    let turn_context = &step_context.turn;
    let is_patch = tool_name == &HookToolName::apply_patch();
    let hooks = with_tool_environment_hooks_for_dispatch(
        sess,
        turn_context,
        &step_context.environments,
        target_environments,
        tool_cwd.as_ref().filter(|_| is_patch),
    )
    .await;
    let mut matcher_names = vec![tool_name.name()];
    matcher_names.extend(tool_name.matcher_aliases().iter().map(String::as_str));
    if hooks.has_blocking_pre_tool_use(&matcher_names) {
        let target_call_id = parent_tool_use_id.unwrap_or(tool_use_id);
        sess.services
            .executed_tool_calls
            .mark_nested_call_blocking_pre_tool_use(target_call_id);
    }
    let tool_target_is_remote =
        tool_target_is_remote(&step_context.environments, target_environments, is_patch);
    let request = PreToolUseRequest {
        session_id: sess.session_id().into(),
        turn_id: turn_context.sub_id.clone(),
        subagent: thread_spawn_subagent_hook_context(sess, turn_context),
        cwd: tool_hook_cwd(&step_context.environments, turn_context),
        tool_cwd: tool_cwd.filter(|_| tool_target_is_remote != Some(true)),
        tool_target_is_remote,
        transcript_path: sess.hook_transcript_path().await,
        model: step_context.settings.model_info.slug.clone(),
        permission_mode: hook_permission_mode(step_context.settings.approval_policy()),
        tool_name: tool_name.name().to_string(),
        matcher_aliases: tool_name.matcher_aliases().to_vec(),
        tool_use_id: tool_use_id.to_owned(),
        parent_tool_use_id: parent_tool_use_id.map(str::to_owned),
        tool_input: tool_input.clone(),
        review_only: context_policy == PreToolUseContextPolicy::RecordedReview,
    };
    let preview_runs = hooks.preview_pre_tool_use(&request);
    emit_hook_started_events(sess, turn_context, preview_runs).await;

    let PreToolUseOutcome {
        hook_events,
        should_block,
        block_reason,
        additional_contexts,
        updated_input,
    } = hooks.run_pre_tool_use(request).await;
    match context_policy {
        PreToolUseContextPolicy::Publish => {
            emit_hook_completed_events(sess, turn_context, hook_events).await;
            record_additional_contexts(sess, turn_context, additional_contexts).await;
        }
        PreToolUseContextPolicy::RecordedReview => {
            report_hook_completions(sess, turn_context, hook_events).await;
        }
    }

    if !should_block {
        return PreToolUseHookResult::Continue { updated_input };
    }

    let Some(reason) = block_reason else {
        return PreToolUseHookResult::Continue {
            updated_input: None,
        };
    };

    let reason = reason.trim_end_matches('.');

    if matches!(tool_name.name(), "Bash" | "apply_patch") {
        PreToolUseHookResult::Blocked(format!("Command blocked by PreToolUse hook: {reason}"))
    } else {
        PreToolUseHookResult::Blocked(format!(
            "Tool call blocked by PreToolUse hook: {reason}. Tool: {}",
            tool_name.name()
        ))
    }
}

#[allow(deprecated)]
fn tool_hook_cwd(environments: &TurnEnvironmentSnapshot, turn: &TurnContext) -> AbsolutePathBuf {
    // Hooks run on the host, so a remote workspace cannot replace the local fallback.
    environments
        .local_environment_cwd()
        .unwrap_or_else(|| turn.cwd.clone())
}

fn tool_target_is_remote(
    environments: &TurnEnvironmentSnapshot,
    target_environments: &[&str],
    is_patch: bool,
) -> Option<bool> {
    let [environment_id] = target_environments else {
        return None;
    };
    let environment = environments
        .turn_environments()
        .find(|environment| environment.selection.environment_id == *environment_id)?;
    let remote = environment.environment().is_remote();
    (remote || is_patch).then_some(remote)
}

async fn permission_request_hook_request(
    sess: &Arc<Session>,
    review_context: &GuardianReviewContext,
    run_id_suffix: &str,
    payload: PermissionRequestPayload,
) -> PermissionRequestRequest {
    let turn_context = review_context.turn();
    PermissionRequestRequest {
        session_id: sess.session_id().into(),
        turn_id: turn_context.sub_id.clone(),
        subagent: thread_spawn_subagent_hook_context(sess, turn_context),
        cwd: tool_hook_cwd(review_context.environments(), turn_context).to_path_buf(),
        tool_cwd: payload.tool_cwd,
        transcript_path: sess.hook_transcript_path().await,
        model: review_context.model_info.slug.clone(),
        permission_mode: hook_permission_mode(review_context.approval_policy),
        tool_name: payload.tool_name.name().to_string(),
        matcher_aliases: payload.tool_name.matcher_aliases().to_vec(),
        run_id_suffix: run_id_suffix.to_string(),
        tool_input: payload.tool_input,
    }
}

// Synchronous PermissionRequest hooks are policy gates. They run before either
// reviewer and can resolve the request without involving Guardian or a person.
pub(crate) async fn run_permission_request_policy_hooks(
    sess: &Arc<Session>,
    review_context: &GuardianReviewContext,
    run_id_suffix: &str,
    payload: PermissionRequestPayload,
    target_environment: &str,
) -> Option<PermissionRequestDecision> {
    let request =
        permission_request_hook_request(sess, review_context, run_id_suffix, payload).await;
    let hooks = with_tool_environment_hooks_for_dispatch(
        sess,
        review_context.turn(),
        review_context.environments(),
        &[target_environment],
        /*tool_cwd*/ None,
    )
    .await;
    let PermissionRequestOutcome {
        hook_events,
        decision,
    } = hooks.run_permission_request_policy(request).await;
    for completed in &hook_events {
        record_hook_completed_event(sess, review_context.turn(), completed);
    }

    decision
}

// Asynchronous PermissionRequest hooks observe actual human approval prompts
// after synchronous policy evaluation.
pub(crate) async fn run_permission_request_observer_hooks(
    sess: &Arc<Session>,
    review_context: &GuardianReviewContext,
    run_id_suffix: &str,
    payload: PermissionRequestPayload,
    target_environment: &str,
) {
    let request =
        permission_request_hook_request(sess, review_context, run_id_suffix, payload).await;
    let hooks = with_tool_environment_hooks_for_dispatch(
        sess,
        review_context.turn(),
        review_context.environments(),
        &[target_environment],
        /*tool_cwd*/ None,
    )
    .await;
    let PermissionRequestOutcome {
        hook_events,
        decision,
    } = hooks.run_permission_request_observers(request).await;
    debug_assert!(decision.is_none());
    for completed in &hook_events {
        record_hook_completed_event(sess, review_context.turn(), completed);
    }
}

/// Runs matching `PostToolUse` hooks after a tool has produced a successful output.
///
/// The payload is already adapted by the tool handler into the stable hook contract. Passing
/// raw internal tool data here would leak implementation details into user hook
/// matchers and hook logs.
pub(crate) async fn run_post_tool_use_hooks(
    sess: &Arc<Session>,
    step_context: &StepContext,
    payload: PostToolUsePayload,
    target_environments: &[&str],
    resolved_hooks: Option<Arc<Hooks>>,
) -> PostToolUseOutcome {
    let turn_context = &step_context.turn;
    let is_patch = payload.tool_name == HookToolName::apply_patch();
    let base_hooks = match resolved_hooks {
        Some(hooks) => hooks,
        None => sess.hooks_for_dispatch().await,
    };
    let hooks = attach_environment_hooks(
        &base_hooks,
        sess,
        turn_context,
        &step_context.environments,
        target_environments,
        payload.tool_cwd.as_ref().filter(|_| is_patch),
    );
    let tool_target_is_remote =
        tool_target_is_remote(&step_context.environments, target_environments, is_patch);
    let request = PostToolUseRequest {
        session_id: sess.session_id().into(),
        turn_id: turn_context.sub_id.clone(),
        subagent: thread_spawn_subagent_hook_context(sess, turn_context),
        cwd: tool_hook_cwd(&step_context.environments, turn_context),
        tool_cwd: payload
            .tool_cwd
            .filter(|_| tool_target_is_remote != Some(true)),
        tool_target_is_remote,
        transcript_path: sess.hook_transcript_path().await,
        model: step_context.settings.model_info.slug.clone(),
        permission_mode: hook_permission_mode(step_context.settings.approval_policy()),
        tool_name: payload.tool_name.name().to_string(),
        matcher_aliases: payload.tool_name.matcher_aliases().to_vec(),
        tool_use_id: payload.tool_use_id,
        parent_tool_use_id: payload.parent_tool_use_id,
        tool_input: payload.tool_input,
        tool_response: payload.tool_response,
    };
    let preview_runs = hooks.preview_post_tool_use(&request);
    emit_hook_started_events(sess, turn_context, preview_runs).await;

    let outcome = hooks.run_post_tool_use(request).await;
    emit_hook_completed_events(sess, turn_context, outcome.hook_events.clone()).await;
    outcome
}

fn build_request_metadata(
    step_context: Option<&StepContext>,
    turn_context: &TurnContext,
) -> Map<String, Value> {
    let settings = step_context
        .map(|step_context| step_context.settings.as_ref())
        .unwrap_or(turn_context.initial_settings.as_ref());
    turn_context
        .turn_metadata_state
        .current_meta_value_for_mcp_request(ExecutionMetadata::from_settings(settings))
        .map(|turn_metadata| {
            Map::from_iter([(
                crate::X_CODEX_TURN_METADATA_HEADER.to_string(),
                turn_metadata,
            )])
        })
        .unwrap_or_default()
}

#[instrument(level = "trace", skip_all)]
pub(crate) async fn run_turn_stop_hooks(
    sess: &Arc<Session>,
    step_context: &Arc<StepContext>,
    stop_hook_active: bool,
    last_assistant_message: Option<String>,
) -> StopOutcome {
    let turn_context = &step_context.turn;
    let subagent = lifecycle_subagent_hook_context(sess, turn_context);
    let (target, transcript_path) = match (&turn_context.session_source, subagent) {
        (source, Some(context)) => {
            let agent_transcript_path = sess.hook_transcript_path().await;
            // A hosted session ID identifies the root, which may not be the immediate parent.
            let parent_transcript_path = if let Some(parent_thread_id) =
                source.parent_thread_id().or(turn_context.parent_thread_id)
            {
                match sess
                    .services
                    .thread_store
                    .read_thread(ReadThreadParams {
                        thread_id: parent_thread_id,
                        include_archived: true,
                        include_history: false,
                    })
                    .await
                {
                    Ok(thread) => thread.rollout_path,
                    Err(error) => {
                        tracing::warn!(
                            parent_thread_id = %parent_thread_id,
                            error = %error,
                            "failed to resolve parent transcript path for subagent hook"
                        );
                        None
                    }
                }
            } else {
                None
            };
            (
                StopHookTarget::SubagentStop {
                    agent_id: context.agent_id,
                    agent_type: context.agent_type,
                    agent_transcript_path,
                },
                parent_transcript_path,
            )
        }
        // Internal/synthetic subagents do not expose user-configured lifecycle
        // hooks, so there is no Stop or SubagentStop request to dispatch.
        (SessionSource::SubAgent(_), None) => return StopOutcome::default(),
        (SessionSource::Internal(InternalSessionSource::MemoryConsolidation), None) => (
            StopHookTarget::MemoryConsolidation,
            sess.hook_transcript_path().await,
        ),
        (_, None) => (StopHookTarget::Stop, sess.hook_transcript_path().await),
    };
    let request_metadata = build_request_metadata(Some(step_context), turn_context);
    let request = codex_hooks::StopRequest {
        session_id: sess.session_id().into(),
        turn_id: turn_context.sub_id.clone(),
        #[allow(deprecated)]
        cwd: turn_context.cwd.clone(),
        transcript_path,
        model: turn_context.model_info().slug.clone(),
        permission_mode: hook_permission_mode(turn_context.approval_policy()),
        request_metadata: (!request_metadata.is_empty()).then_some(request_metadata),
        stop_hook_active,
        last_assistant_message,
        target,
    };
    let executor_hook_sources = step_context.executor_hook_sources.clone();
    let hooks = with_environment_hooks_for_dispatch(sess, turn_context, &step_context.environments)
        .await
        .with_executor_hooks(executor_hook_sources);
    emit_hook_started_events(sess, turn_context, hooks.preview_stop(&request)).await;

    let mut outcome = hooks.run_stop(request).await;
    emit_hook_completed_events(sess, turn_context, std::mem::take(&mut outcome.hook_events)).await;
    outcome
}

#[instrument(level = "trace", skip_all)]
pub(crate) async fn run_session_end_hooks(sess: &Arc<Session>) {
    // A hosted child can share the root's session ID without a SubAgent session source.
    if sess.session_id() != SessionId::from(sess.thread_id()) {
        return;
    }

    // Building a turn can read plugins and skills from a remote executor. Check
    // the captured hook declarations before spending any of the shutdown deadline.
    let environments = sess.services.turn_environments.snapshot_now();
    let has_environment_end_hooks = environments.turn_environments().any(|environment| {
        !environment
            .config()
            .environment_hooks
            .session_end
            .is_empty()
    });
    let session_hooks = sess.hooks_for_dispatch().await;
    if !has_environment_end_hooks && session_hooks.preview_session_end().is_empty() {
        return;
    }

    let turn_context = sess.new_default_turn().await;
    let hooks = attach_environment_hooks(
        &session_hooks,
        sess,
        &turn_context,
        &environments,
        &[],
        /*tool_cwd*/ None,
    );
    let preview_runs = hooks.preview_session_end();
    if preview_runs.is_empty() {
        return;
    }

    // SessionEnd is root-only; ThreadSpawn uses SubagentStart/SubagentStop and other subagents
    // are internal implementation details.
    if matches!(&turn_context.session_source, SessionSource::SubAgent(_)) {
        return;
    }

    let request = codex_hooks::SessionEndRequest {
        session_id: sess.session_id().into(),
        turn_id: turn_context.sub_id.clone(),
        #[allow(deprecated)]
        cwd: turn_context.cwd.clone(),
        transcript_path: sess.hook_transcript_path().await,
    };
    if let Err(err) = sess.flush_rollout().await {
        tracing::warn!("failed to flush transcript before SessionEnd hook: {err}");
    }
    emit_hook_started_events(sess, &turn_context, preview_runs).await;

    let outcome = hooks.run_session_end(request).await;
    emit_hook_completed_events(sess, &turn_context, outcome.hook_events).await;
}

pub(crate) async fn run_turn_interrupt_hooks(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    turn_state: &Mutex<TurnState>,
) {
    if matches!(&turn_context.session_source, SessionSource::SubAgent(_)) {
        return;
    }

    // The active turn has already been detached. Reuse only its last executing step's discovery.
    let last_known_step_context = turn_state.lock().await.last_known_step_context.clone();
    let executor_hook_sources = last_known_step_context
        .as_deref()
        .map(|step| step.executor_hook_sources.clone())
        .unwrap_or_default();
    let has_executor_hooks = !executor_hook_sources.is_empty();
    let session_hooks = sess.hooks_for_dispatch().await;
    let hooks = last_known_step_context
        .as_deref()
        .map_or_else(
            || (*session_hooks).clone(),
            |step| {
                attach_environment_hooks(
                    &session_hooks,
                    sess,
                    &step.turn,
                    &step.environments,
                    &[],
                    /*tool_cwd*/ None,
                )
            },
        )
        .with_executor_hooks(executor_hook_sources);
    let preview_runs = hooks.preview_interrupt();
    if preview_runs.is_empty() && !has_executor_hooks {
        return;
    }

    let request_metadata = build_request_metadata(last_known_step_context.as_deref(), turn_context);
    let request = InterruptRequest {
        session_id: sess.session_id().into(),
        turn_id: turn_context.sub_id.clone(),
        #[allow(deprecated)]
        cwd: turn_context.cwd.clone(),
        transcript_path: sess.hook_transcript_path().await,
        model: turn_context.model_info().slug.clone(),
        permission_mode: hook_permission_mode(turn_context.approval_policy()),
        request_metadata: (!request_metadata.is_empty()).then_some(request_metadata),
    };
    if let Err(err) = sess.flush_rollout().await {
        tracing::warn!("failed to flush transcript before Interrupt hook: {err}");
    }
    emit_hook_started_events(sess, turn_context, preview_runs).await;

    let outcome = hooks.run_interrupt(request).await;
    emit_hook_completed_events(sess, turn_context, outcome.hook_events).await;
}

pub(crate) async fn run_pre_compact_hooks(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    trigger: CompactionTrigger,
) -> PreCompactHookOutcome {
    let request = codex_hooks::PreCompactRequest {
        session_id: sess.session_id().into(),
        turn_id: turn_context.sub_id.clone(),
        subagent: thread_spawn_subagent_hook_context(sess, turn_context),
        #[allow(deprecated)]
        cwd: turn_context.cwd.clone(),
        transcript_path: sess.hook_transcript_path().await,
        model: turn_context.model_info().slug.clone(),
        trigger: compaction_trigger_label(trigger).to_string(),
    };
    let hooks = with_environment_hooks_for_dispatch(
        sess,
        turn_context,
        &turn_context.initial_environments.refresh_readiness(),
    )
    .await;
    let preview_runs = hooks.preview_pre_compact(&request);
    emit_hook_started_events(sess, turn_context, preview_runs).await;

    let outcome = hooks.run_pre_compact(request).await;
    emit_hook_completed_events(sess, turn_context, outcome.hook_events).await;
    if outcome.should_stop {
        PreCompactHookOutcome::Stopped
    } else {
        PreCompactHookOutcome::Continue
    }
}

pub(crate) enum PreCompactHookOutcome {
    Continue,
    Stopped,
}

pub(crate) enum PostCompactHookOutcome {
    Continue,
    Stopped,
}

pub(crate) async fn run_post_compact_hooks(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    trigger: CompactionTrigger,
) -> PostCompactHookOutcome {
    let request = codex_hooks::PostCompactRequest {
        session_id: sess.session_id().into(),
        turn_id: turn_context.sub_id.clone(),
        subagent: thread_spawn_subagent_hook_context(sess, turn_context),
        #[allow(deprecated)]
        cwd: turn_context.cwd.clone(),
        transcript_path: sess.hook_transcript_path().await,
        model: turn_context.model_info().slug.clone(),
        trigger: compaction_trigger_label(trigger).to_string(),
    };
    let hooks = with_environment_hooks_for_dispatch(
        sess,
        turn_context,
        &turn_context.initial_environments.refresh_readiness(),
    )
    .await;
    let preview_runs = hooks.preview_post_compact(&request);
    emit_hook_started_events(sess, turn_context, preview_runs).await;

    let outcome = hooks.run_post_compact(request).await;
    emit_hook_completed_events(sess, turn_context, outcome.hook_events).await;
    if outcome.should_stop {
        PostCompactHookOutcome::Stopped
    } else {
        PostCompactHookOutcome::Continue
    }
}

pub(crate) fn legacy_notify_input_messages(input: &[ResponseItem]) -> Vec<String> {
    input
        .iter()
        .filter_map(|item| {
            let ResponseItem::Message { role, content, .. } = item else {
                return None;
            };
            if role != "user" || is_contextual_user_message_content(content) {
                return None;
            }
            Some(
                user_input_parts(content)
                    .filter_map(|(_, part)| match part {
                        ContentItem::InputText { text } => Some(text.as_str()),
                        ContentItem::InputImage { .. }
                        | ContentItem::InputAudio { .. }
                        | ContentItem::OutputText { .. } => None,
                    })
                    .collect(),
            )
        })
        .collect()
}

#[instrument(level = "trace", skip_all)]
pub(crate) async fn run_legacy_after_agent_hook(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    input_messages: Vec<String>,
    last_assistant_message: Option<String>,
) -> bool {
    let mut abort_message = None;
    let hooks = sess.hooks();
    for hook_outcome in hooks
        .dispatch(codex_hooks::HookPayload {
            session_id: sess.session_id().into(),
            #[allow(deprecated)]
            cwd: turn_context.cwd.clone(),
            client: turn_context.app_server_client_name.clone(),
            triggered_at: chrono::Utc::now(),
            hook_event: codex_hooks::HookEvent::AfterAgent {
                event: codex_hooks::HookEventAfterAgent {
                    thread_id: sess.thread_id,
                    turn_id: turn_context.sub_id.clone(),
                    input_messages,
                    last_assistant_message,
                },
            },
        })
        .await
    {
        let hook_name = hook_outcome.hook_name;
        let (error, should_abort) = match hook_outcome.result {
            codex_hooks::HookResult::Success => continue,
            codex_hooks::HookResult::FailedContinue(error) => (error, false),
            codex_hooks::HookResult::FailedAbort(error) => (error, true),
        };
        let action = if should_abort {
            "aborting operation"
        } else {
            "continuing"
        };
        tracing::warn!(
            turn_id = %turn_context.sub_id,
            hook_name = %hook_name,
            error = %error,
            "after_agent hook failed; {action}"
        );
        if should_abort && abort_message.is_none() {
            abort_message = Some(format!(
                "after_agent hook '{hook_name}' failed and aborted turn completion: {error}"
            ));
        }
    }
    let Some(message) = abort_message else {
        return false;
    };
    let event = EventMsg::Error(codex_protocol::protocol::ErrorEvent {
        misalignment: None,
        message,
        codex_error_info: Some(CodexErrorInfo::Other),
    });
    sess.send_event(turn_context, event).await;
    true
}

pub(crate) async fn inspect_pending_input(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    pending_input_item: &TurnInput,
) -> HookRuntimeOutcome {
    match pending_input_item {
        TurnInput::UserInput { content, .. } => {
            let request = UserPromptSubmitRequest {
                session_id: sess.session_id().into(),
                turn_id: turn_context.sub_id.clone(),
                subagent: thread_spawn_subagent_hook_context(sess, turn_context),
                #[allow(deprecated)]
                cwd: turn_context.cwd.clone(),
                transcript_path: sess.hook_transcript_path().await,
                model: turn_context.model_info().slug.clone(),
                permission_mode: hook_permission_mode(turn_context.approval_policy()),
                prompt: content
                    .iter()
                    .filter_map(ResolvedUserInput::as_text)
                    .collect(),
            };
            let hooks = with_environment_hooks_for_dispatch(
                sess,
                turn_context,
                &turn_context.initial_environments.refresh_readiness(),
            )
            .await;
            let preview_runs = hooks.preview_user_prompt_submit(&request);
            run_context_injecting_hook(
                sess,
                turn_context,
                preview_runs,
                hooks.run_user_prompt_submit(request),
            )
            .await
        }
        TurnInput::ResponseItem(_) | TurnInput::FunctionCallOutput(_) => HookRuntimeOutcome {
            should_stop: false,
            additional_contexts: Vec::new(),
        },
        TurnInput::InterAgentCommunication(_) => HookRuntimeOutcome {
            should_stop: false,
            additional_contexts: Vec::new(),
        },
    }
}

pub(crate) async fn record_pending_input(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    model_info: &ModelInfo,
    pending_input: TurnInput,
    additional_contexts: Vec<codex_hooks::HookContext>,
    persist_context: PersistContext,
) -> std::io::Result<()> {
    match pending_input {
        TurnInput::UserInput {
            content,
            client_id,
            metadata,
        } => {
            sess.record_user_prompt_and_emit_turn_item(
                turn_context.as_ref(),
                model_info,
                content.as_slice(),
                client_id,
                metadata,
                persist_context,
            )
            .await?;
        }
        // Raw steers can imitate any context wrapper and have no verified source.
        TurnInput::ResponseItem(item) => {
            sess.record_input_item(turn_context, model_info, item, InputOrigin::UNKNOWN)
                .await?;
        }
        TurnInput::FunctionCallOutput(item) => {
            sess.record_input_item(turn_context, model_info, item.clone(), InputOrigin::UNKNOWN)
                .await?;
            if let ResponseItem::FunctionCallOutput {
                id: Some(id),
                name: Some(name),
                namespace,
                output,
                ..
            } = item.item
            {
                let item = TurnItem::FunctionCallOutput(FunctionCallOutputItem {
                    id: id.to_string(),
                    name,
                    namespace,
                    output: output.body,
                });
                sess.emit_turn_item_started(turn_context, &item).await;
                sess.emit_turn_item_completed(turn_context, item).await;
            }
            sess.ensure_rollout_materialized(persist_context).await;
        }
        TurnInput::InterAgentCommunication(communication) => {
            sess.record_inter_agent_communication(turn_context, model_info, communication)
                .await;
            sess.ensure_rollout_materialized(persist_context).await;
        }
    }
    record_additional_contexts(sess, turn_context, additional_contexts).await;
    Ok(())
}

/// Processes finished async hook results at a safe turn boundary.
///
/// Before the user prompt, records additional context directly into conversation
/// history so results from a previous turn appear before the new prompt. After
/// sampling, injects context into the active turn's pending-input queue so it
/// reaches the next sampling request. Warnings and telemetry are handled in both
/// cases.
pub(crate) async fn drain_async_hook_results(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    before_user_prompt: bool,
) {
    while let Ok(result) = sess.async_hook_results.try_recv() {
        let additional_contexts = result
            .run
            .entries
            .iter()
            .filter(|entry| entry.kind == HookOutputEntryKind::Context)
            .map(|entry| codex_hooks::HookContext {
                payload: codex_hooks::HookContextPayload::Text(entry.text.clone()),
                metadata: codex_protocol::models::ContentItemMetadata::command_hook(),
            })
            .collect::<Vec<_>>();

        if before_user_prompt {
            record_additional_contexts(sess, turn_context, additional_contexts).await;
        } else if !additional_contexts.is_empty() {
            let _ = sess
                .inject_hook_context_if_running(additional_context_messages(additional_contexts))
                .await;
        }

        for entry in &result.run.entries {
            if entry.kind == HookOutputEntryKind::Warning {
                sess.send_event(
                    turn_context,
                    EventMsg::Warning(WarningEvent {
                        message: entry.text.clone(),
                    }),
                )
                .await;
            }
        }

        emit_hook_completed_events(sess, turn_context, vec![result]).await;
    }
}

async fn run_context_injecting_hook<Fut, Outcome>(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    preview_runs: Vec<HookRunSummary>,
    outcome_future: Fut,
) -> HookRuntimeOutcome
where
    Fut: Future<Output = Outcome>,
    Outcome: Into<ContextInjectingHookOutcome>,
{
    emit_hook_started_events(sess, turn_context, preview_runs).await;

    let outcome = outcome_future.await.into();
    emit_hook_completed_events(sess, turn_context, outcome.hook_events).await;
    outcome.outcome
}

impl HookRuntimeOutcome {
    async fn record_additional_contexts(
        self,
        sess: &Arc<Session>,
        turn_context: &Arc<TurnContext>,
    ) -> bool {
        record_additional_contexts(sess, turn_context, self.additional_contexts).await;

        self.should_stop
    }
}

pub(crate) async fn record_additional_contexts(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    additional_contexts: Vec<codex_hooks::HookContext>,
) {
    let developer_messages = additional_context_messages(additional_contexts);
    if developer_messages.is_empty() {
        return;
    }

    sess.record_conversation_items(
        turn_context,
        turn_context.model_info(),
        developer_messages.as_slice(),
    )
    .await;
}

fn additional_context_messages(
    additional_contexts: Vec<codex_hooks::HookContext>,
) -> Vec<ResponseItem> {
    additional_contexts
        .into_iter()
        .map(|context| match context.payload {
            codex_hooks::HookContextPayload::Text(text) => {
                ContextualUserFragment::into(HookAdditionalContext::new(text, context.metadata))
            }
            codex_hooks::HookContextPayload::EncryptedToolOutput {
                name,
                namespace,
                encrypted_content,
            } => ResponseItem::FunctionCallOutput {
                id: None,
                call_id: None,
                name: Some(name),
                namespace,
                output: codex_protocol::models::FunctionCallOutputPayload::from_content_items(
                    vec![
                        codex_protocol::models::FunctionCallOutputContentItem::EncryptedContent {
                            encrypted_content,
                        },
                    ],
                ),
                internal_chat_message_metadata_passthrough: Some(
                    codex_protocol::models::InternalChatMessageMetadataPassthrough {
                        content_item_metadata: Some(vec![context.metadata]),
                        ..Default::default()
                    },
                ),
            },
        })
        .collect()
}

fn should_emit_hook_notification(run: &HookRunSummary) -> bool {
    !run.builtin && run.execution_mode == HookExecutionMode::Sync
}

async fn emit_hook_started_events(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    preview_runs: Vec<HookRunSummary>,
) {
    for run in preview_runs
        .into_iter()
        .filter(should_emit_hook_notification)
    {
        sess.send_event(
            turn_context,
            EventMsg::HookStarted(HookStartedEvent {
                turn_id: Some(turn_context.sub_id.clone()),
                run,
            }),
        )
        .await;
    }
}

pub(crate) async fn emit_hook_completed_events(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    completed_events: Vec<HookCompletedEvent>,
) {
    if turn_context.config.memories.disable_on_external_context
        && completed_events.iter().any(|completed| {
            completed.run.handler_type == HookHandlerType::McpTool
                && matches!(
                    completed.run.status,
                    HookRunStatus::Completed | HookRunStatus::Blocked | HookRunStatus::Stopped
                )
        })
    {
        state_db::mark_thread_memory_mode_polluted(
            sess.services.state_db.as_deref(),
            sess.thread_id,
            "mcp_tool_hook",
        )
        .await;
    }

    report_hook_completions(sess, turn_context, completed_events).await;
}

async fn report_hook_completions(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    completed_events: Vec<HookCompletedEvent>,
) {
    for completed in completed_events {
        record_hook_completed_event(sess, turn_context, &completed);
        if should_emit_hook_notification(&completed.run) {
            sess.send_event(turn_context, EventMsg::HookCompleted(completed))
                .await;
        }
    }
}

fn record_hook_completed_event(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    completed: &HookCompletedEvent,
) {
    emit_hook_completed_metrics(turn_context, completed);
    track_hook_completed_analytics(sess, turn_context, completed);
}

fn emit_hook_completed_metrics(turn_context: &TurnContext, completed: &HookCompletedEvent) {
    let tags = hook_run_metric_tags(&completed.run);
    turn_context
        .session_telemetry
        .counter(HOOK_RUN_METRIC, /*inc*/ 1, &tags);
    if let Some(duration_ms) = completed.run.duration_ms
        && let Ok(duration_ms) = u64::try_from(duration_ms)
    {
        turn_context.session_telemetry.record_duration(
            HOOK_RUN_DURATION_METRIC,
            Duration::from_millis(duration_ms),
            &tags,
        );
    }
}

fn track_hook_completed_analytics(
    sess: &Arc<Session>,
    turn_context: &Arc<TurnContext>,
    completed: &HookCompletedEvent,
) {
    let (tracking, hook) =
        hook_run_analytics_payload(sess.thread_id.to_string(), turn_context, completed);
    sess.services
        .analytics_events_client
        .track_hook_run(tracking, hook);
}

fn hook_run_analytics_payload(
    thread_id: String,
    turn_context: &TurnContext,
    completed: &HookCompletedEvent,
) -> (codex_analytics::TrackEventsContext, HookRunFact) {
    (
        build_track_events_context(
            turn_context.model_info().slug.clone(),
            thread_id,
            completed
                .turn_id
                .clone()
                .unwrap_or_else(|| turn_context.sub_id.clone()),
            turn_context.originator.clone(),
            /*turn_metadata*/ None,
        ),
        HookRunFact {
            event_name: completed.run.event_name,
            hook_source: completed.run.source,
            handler_type: completed.run.handler_type,
            execution_mode: completed.run.execution_mode,
            status: completed.run.status,
        },
    )
}

fn hook_run_metric_tags(run: &HookRunSummary) -> [(&'static str, &'static str); 5] {
    let hook_name = match run.event_name {
        HookEventName::PreToolUse => "PreToolUse",
        HookEventName::PermissionRequest => "PermissionRequest",
        HookEventName::Notification => "Notification",
        HookEventName::PostToolUse => "PostToolUse",
        HookEventName::PreCompact => "PreCompact",
        HookEventName::PostCompact => "PostCompact",
        HookEventName::PreModelRequest => "PreModelRequest",
        HookEventName::PostModelRequest => "PostModelRequest",
        HookEventName::SessionStart => "SessionStart",
        HookEventName::SessionEnd => "SessionEnd",
        HookEventName::UserPromptSubmit => "UserPromptSubmit",
        HookEventName::SubagentStart => "SubagentStart",
        HookEventName::SubagentStop => "SubagentStop",
        HookEventName::Stop => "Stop",
        HookEventName::Interrupt => "Interrupt",
    };
    let hook_source = match run.source {
        HookSource::System => "system",
        HookSource::User => "user",
        HookSource::Project => "project",
        HookSource::Mdm => "mdm",
        HookSource::SessionFlags => "session_flags",
        HookSource::Plugin => "plugin",
        HookSource::CloudRequirements => "cloud_requirements",
        HookSource::CloudManagedConfig => "cloud_managed_config",
        HookSource::LegacyManagedConfigFile => "legacy_managed_config_file",
        HookSource::LegacyManagedConfigMdm => "legacy_managed_config_mdm",
        HookSource::Unknown => "unknown",
    };
    let status = match run.status {
        HookRunStatus::Running => "running",
        HookRunStatus::Completed => "completed",
        HookRunStatus::Failed => "failed",
        HookRunStatus::Blocked => "blocked",
        HookRunStatus::Stopped => "stopped",
    };
    [
        ("hook_name", hook_name),
        ("source", hook_source),
        ("status", status),
        ("handler_type", hook_handler_type_label(run.handler_type)),
        (
            "execution_mode",
            hook_execution_mode_label(run.execution_mode),
        ),
    ]
}

fn hook_permission_mode(approval_policy: AskForApproval) -> String {
    match approval_policy {
        AskForApproval::Never => "bypassPermissions",
        AskForApproval::UnlessTrusted | AskForApproval::OnRequest | AskForApproval::Granular(_) => {
            "default"
        }
    }
    .to_string()
}

/// Hosted workers keep the host's session source and inherit the root's session ID.
fn lifecycle_subagent_hook_context(
    sess: &Arc<Session>,
    turn_context: &TurnContext,
) -> Option<SubagentHookContext> {
    if sess.is_hosted_worker() && !turn_context.session_source.is_non_root_agent() {
        return Some(subagent_hook_context(sess, /*agent_role*/ &None));
    }
    thread_spawn_subagent_hook_context(sess, turn_context)
}

fn thread_spawn_subagent_hook_context(
    sess: &Arc<Session>,
    turn_context: &TurnContext,
) -> Option<SubagentHookContext> {
    match &turn_context.session_source {
        SessionSource::SubAgent(SubAgentSource::ThreadSpawn { agent_role, .. }) => {
            Some(subagent_hook_context(sess, agent_role))
        }
        _ => None,
    }
}

fn subagent_hook_context(sess: &Arc<Session>, agent_role: &Option<String>) -> SubagentHookContext {
    SubagentHookContext {
        agent_id: sess.thread_id().to_string(),
        agent_type: agent_role
            .clone()
            .unwrap_or_else(|| crate::agent::role::DEFAULT_ROLE_NAME.to_string()),
    }
}

fn compaction_trigger_label(value: CompactionTrigger) -> &'static str {
    match value {
        CompactionTrigger::Manual => "manual",
        CompactionTrigger::Auto => "auto",
    }
}

fn is_memory_consolidation_step(step: &StepContext) -> bool {
    matches!(
        step.turn.session_source,
        SessionSource::Internal(InternalSessionSource::MemoryConsolidation)
            | SessionSource::SubAgent(SubAgentSource::MemoryConsolidation)
    )
}

fn model_request_hooks_from_base(
    base: &codex_hooks::Hooks,
    session: &Arc<Session>,
    step: &StepContext,
) -> Arc<codex_hooks::Hooks> {
    if is_memory_consolidation_step(step) {
        Arc::new(base.for_memory_consolidation(step.executor_hook_sources.clone()))
    } else {
        Arc::new(attach_environment_hooks(
            base,
            session,
            &step.turn,
            &step.environments,
            &[],
            /*tool_cwd*/ None,
        ))
    }
}

async fn run_model_request_hooks(
    session: &Arc<Session>,
    step: &StepContext,
    hooks: &codex_hooks::Hooks,
    request: codex_hooks::ModelRequestHookInput,
) -> codex_hooks::ModelRequestHookOutcome {
    emit_hook_started_events(session, &step.turn, hooks.preview_model_request(&request)).await;
    let (events, outcome) = hooks.run_model_request(request, |_| {}).await;
    emit_hook_completed_events(session, &step.turn, events).await;
    outcome
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use codex_otel::HOOK_RUN_DURATION_METRIC;
    use codex_otel::HOOK_RUN_METRIC;
    use codex_otel::MetricsClient;
    use codex_otel::MetricsConfig;
    use codex_protocol::models::ContentItem;
    use codex_protocol::protocol::HookEventName;
    use codex_protocol::protocol::HookExecutionMode;
    use codex_protocol::protocol::HookHandlerType;
    use codex_protocol::protocol::HookRunStatus;
    use codex_protocol::protocol::HookScope;
    use codex_protocol::protocol::HookSource;
    use opentelemetry_sdk::metrics::InMemoryMetricExporter;
    use opentelemetry_sdk::metrics::data::AggregatedMetrics;
    use opentelemetry_sdk::metrics::data::HistogramDataPoint;
    use opentelemetry_sdk::metrics::data::MetricData;
    use opentelemetry_sdk::metrics::data::SumDataPoint;
    use pretty_assertions::assert_eq;

    use super::additional_context_messages;
    use super::emit_hook_completed_events;
    use super::emit_hook_started_events;
    use super::hook_run_analytics_payload;
    use super::hook_run_metric_tags;
    use crate::session::tests::make_session_and_context;
    use crate::session::tests::make_session_and_context_with_rx;
    use codex_protocol::protocol::HookCompletedEvent;
    use codex_protocol::protocol::HookRunSummary;
    use codex_utils_absolute_path::test_support::PathBufExt;
    use codex_utils_absolute_path::test_support::test_path_buf;

    #[tokio::test]
    async fn stored_notification_context_releases_its_session() {
        let (session, turn_context) = make_session_and_context().await;
        let session = std::sync::Arc::new(session);
        let turn_context = std::sync::Arc::new(turn_context);
        let weak = std::sync::Arc::downgrade(&session);
        let context = super::NotificationHookContext::capture(&session, &turn_context).await;
        *session.completed_turn_hook_context.lock().await = Some(context);
        drop(turn_context);
        drop(session);
        assert!(weak.upgrade().is_none());
    }

    #[tokio::test]
    async fn notification_context_stale_plugin_x_preserves_plugin_y_eligibility()
    -> anyhow::Result<()> {
        let codex_home = tempfile::tempdir()?;
        let home = codex_home.path().to_path_buf();
        let config_file = home.join(codex_config::CONFIG_TOML_FILE);
        let log_file = home.join("notification.log");
        let source_x = tempfile::tempdir()?;
        let source_y = tempfile::tempdir()?;
        let id_x = codex_plugin::PluginId::parse("plugin-x@test")?;
        let id_y = codex_plugin::PluginId::parse("plugin-y@test")?;
        let base_config = "[features]\nplugins = true\nhooks = true\n[plugins.\"plugin-x@test\"]\nenabled = true\n[plugins.\"plugin-y@test\"]\nenabled = true\n";
        std::fs::write(&config_file, base_config)?;

        let (session, turn, _rx) =
            crate::session::tests::make_session_and_context_with_auth_config_home_and_rx(
                codex_login::CodexAuth::from_api_key("Test API Key"),
                Vec::new(),
                &home,
                |_| {},
            )
            .await;

        let install_plugin = |source: &std::path::Path,
                              name: &str,
                              id: &codex_plugin::PluginId,
                              version: &str,
                              tag: &str|
         -> anyhow::Result<()> {
            std::fs::create_dir_all(source.join(".codex-plugin"))?;
            std::fs::create_dir_all(source.join("hooks"))?;
            std::fs::write(
                source.join(".codex-plugin/plugin.json"),
                format!(r#"{{"name":"{name}","version":"{version}"}}"#),
            )?;
            std::fs::write(
                source.join("hooks/notify.py"),
                format!(
                    "from pathlib import Path\nwith Path(r\"{}\").open(\"a\", encoding=\"utf-8\") as f:\n    f.write(\"{tag}\\n\")\n",
                    log_file.display()
                ),
            )?;
            std::fs::write(
                source.join("hooks/hooks.json"),
                r#"{
  "hooks": {
    "Notification": [{
      "hooks": [{
        "type": "command",
        "command": "python3 ${PLUGIN_ROOT}/hooks/notify.py"
      }]
    }]
  }
}"#,
            )?;
            codex_core_plugins::store::PluginStore::new(home.clone()).install(
                codex_utils_absolute_path::AbsolutePathBuf::try_from(source.to_path_buf())?,
                id.clone(),
            )?;
            Ok(())
        };

        let approve_all = |plugins_manager: Arc<codex_core_plugins::PluginsManager>| {
            let home = home.clone();
            let config_file = config_file.clone();
            async move {
                std::fs::write(&config_file, base_config)?;
                let cfg = crate::config::ConfigBuilder::default()
                    .codex_home(home)
                    .build()
                    .await?;
                let outcome = plugins_manager
                    .plugins_for_config(&cfg.plugins_config_input())
                    .await;
                let listed = codex_hooks::list_hooks(codex_hooks::HooksConfig {
                    feature_enabled: true,
                    plugin_hook_sources: outcome.effective_plugin_hook_sources(),
                    ..Default::default()
                });
                let mut body = String::from(base_config);
                for hook in listed.hooks {
                    let (decl, content) = hook.current_hash.split_once('/').expect("plugin hash");
                    let escaped_key = serde_json::to_string(&hook.key)?;
                    body.push_str(&format!(
                        "\n[hooks.state.{escaped_key}]\ntrusted_hash = \"{decl}\"\ntrusted_content_hash = \"{content}\"\n"
                    ));
                }
                std::fs::write(&config_file, body)?;
                anyhow::Ok(())
            }
        };

        // Turn 1: both X (1.0.0) and Y (1.0.0) are enabled and approved.
        install_plugin(source_x.path(), "plugin-x", &id_x, "1.0.0", "x-v1")?;
        install_plugin(source_y.path(), "plugin-y", &id_y, "1.0.0", "y-v1")?;
        approve_all(Arc::clone(&session.services.plugins_manager)).await?;
        session.reload_user_config_layer().await;

        let turn1_ctx = super::NotificationHookContext::capture(&session, &turn).await;

        // Later turn disables Y while X upgrades 1.0.0 -> 2.0.0 (approved).
        let mut turn2 = Arc::try_unwrap(session.new_default_turn().await)
            .unwrap_or_else(|_| panic!("expected unique turn2"));
        turn2.disabled_plugin_ids = vec!["plugin-y@test".to_string()];
        session.activate_plugin_selection(&turn2).await;
        install_plugin(source_x.path(), "plugin-x", &id_x, "2.0.0", "x-v2")?;
        approve_all(Arc::clone(&session.services.plugins_manager)).await?;

        // Turn 1's notification lifecycle runs: X must refresh to v2, and Y must
        // preserve its Turn 1 lifecycle eligibility (run y-v1, NOT be dropped by Turn 2).
        super::run_notification_hook_with_context(
            &session,
            turn1_ctx,
            codex_hooks::NotificationType::UserInputRequest,
        )
        .await;
        let recorded = std::fs::read_to_string(&log_file)?;
        assert!(
            recorded.contains("x-v2\n"),
            "X should refresh to v2: {recorded}"
        );
        assert!(
            recorded.contains("y-v1\n"),
            "Y must preserve its Turn 1 lifecycle eligibility across Turn 2 selection change: {recorded}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_notification_while_refresh_lock_held_still_emits_y_open_and_complete_in_order()
    -> anyhow::Result<()> {
        let codex_home = tempfile::tempdir()?;
        let home = codex_home.path().to_path_buf();
        let config_file = home.join(codex_config::CONFIG_TOML_FILE);
        let log_file = home.join("notification-lifecycle.log");
        let source_x = tempfile::tempdir()?;
        let source_y = tempfile::tempdir()?;
        let id_x = codex_plugin::PluginId::parse("plugin-x@test")?;
        let id_y = codex_plugin::PluginId::parse("plugin-y@test")?;
        let base_config = "[features]\nplugins = true\nhooks = true\n[plugins.\"plugin-x@test\"]\nenabled = true\n[plugins.\"plugin-y@test\"]\nenabled = true\n";
        std::fs::write(&config_file, base_config)?;

        let (session, turn, _rx) =
            crate::session::tests::make_session_and_context_with_auth_config_home_and_rx(
                codex_login::CodexAuth::from_api_key("Test API Key"),
                Vec::new(),
                &home,
                |_| {},
            )
            .await;

        let install_plugin = |source: &std::path::Path,
                              name: &str,
                              id: &codex_plugin::PluginId,
                              version: &str,
                              include_notification: bool|
         -> anyhow::Result<()> {
            std::fs::create_dir_all(source.join(".codex-plugin"))?;
            std::fs::create_dir_all(source.join("hooks"))?;
            std::fs::write(
                source.join(".codex-plugin/plugin.json"),
                format!(r#"{{"name":"{name}","version":"{version}"}}"#),
            )?;
            std::fs::write(
                source.join("hooks/notify.py"),
                format!(
                    "import json, sys\nfrom pathlib import Path\npayload = json.load(sys.stdin)\nwith Path(r\"{}\").open(\"a\", encoding=\"utf-8\") as f:\n    f.write(f\"{name}:{{payload.get('notification_type')}}\\n\")\n",
                    log_file.display()
                ),
            )?;
            let hooks_json = if include_notification {
                r#"{"hooks":{"Notification":[{"hooks":[{"type":"command","command":"python3 ${PLUGIN_ROOT}/hooks/notify.py"}]}]}}"#
            } else {
                r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"python3 ${PLUGIN_ROOT}/hooks/notify.py"}]}]}}"#
            };
            std::fs::write(source.join("hooks/hooks.json"), hooks_json)?;
            codex_core_plugins::store::PluginStore::new(home.clone()).install(
                codex_utils_absolute_path::AbsolutePathBuf::try_from(source.to_path_buf())?,
                id.clone(),
            )?;
            Ok(())
        };

        let approve_all = |plugins_manager: Arc<codex_core_plugins::PluginsManager>| {
            let home = home.clone();
            let config_file = config_file.clone();
            async move {
                std::fs::write(&config_file, base_config)?;
                let cfg = crate::config::ConfigBuilder::default()
                    .codex_home(home)
                    .build()
                    .await?;
                let outcome = plugins_manager
                    .plugins_for_config(&cfg.plugins_config_input())
                    .await;
                let listed = codex_hooks::list_hooks(codex_hooks::HooksConfig {
                    feature_enabled: true,
                    plugin_hook_sources: outcome.effective_plugin_hook_sources(),
                    ..Default::default()
                });
                let mut body = String::from(base_config);
                for hook in listed.hooks {
                    let (decl, content) = hook.current_hash.split_once('/').expect("plugin hash");
                    let escaped_key = serde_json::to_string(&hook.key)?;
                    body.push_str(&format!(
                        "\n[hooks.state.{escaped_key}]\ntrusted_hash = \"{decl}\"\ntrusted_content_hash = \"{content}\"\n"
                    ));
                }
                std::fs::write(&config_file, body)?;
                anyhow::Ok(())
            }
        };

        install_plugin(source_x.path(), "plugin-x", &id_x, "1.0.0", false)?;
        install_plugin(source_y.path(), "plugin-y", &id_y, "1.0.0", true)?;
        approve_all(Arc::clone(&session.services.plugins_manager)).await?;
        session.reload_user_config_layer().await;

        let ctx = super::NotificationHookContext::capture(&session, &turn).await;
        // Make plugin X stale (upgraded 1.0.0 -> 2.0.0) while plugin Y remains intact.
        install_plugin(source_x.path(), "plugin-x", &id_x, "2.0.0", false)?;
        approve_all(Arc::clone(&session.services.plugins_manager)).await?;

        // Hold hook_refresh_lock, expose notification lifecycle, cancel the request future, then release lock.
        let refresh_guard = session.hook_refresh_lock.lock().await;
        {
            let mut fut = std::pin::pin!(super::begin_notification_lifecycle_with_context(
                &session,
                ctx,
                codex_hooks::NotificationType::UserInputRequest,
                codex_hooks::NotificationType::UserInputComplete,
            ));
            let _ = tokio::time::timeout(std::time::Duration::from_millis(50), &mut fut).await;
            // Dropping `fut` simulates user cancelling the exposed user-input request while refresh waits on lock.
        }
        drop(refresh_guard);

        // Wait for owned open + Drop completion tasks to finish.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(text) = std::fs::read_to_string(&log_file)
                    && text.lines().count() >= 2
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("expected Y open and completion notifications after cancellation");
        let lines: Vec<String> = std::fs::read_to_string(&log_file)?
            .lines()
            .map(ToOwned::to_owned)
            .collect();
        assert_eq!(
            lines,
            vec![
                "plugin-y:user_input_request".to_string(),
                "plugin-y:user_input_complete".to_string(),
            ],
            "intact Y must emit exactly one opening and one completion notification in order"
        );
        Ok(())
    }

    #[test]
    fn additional_context_messages_stay_separate_and_ordered() {
        let messages = additional_context_messages(vec![
            codex_hooks::HookContext::harness("first tide note".to_string()),
            codex_hooks::HookContext::harness("second tide note".to_string()),
        ]);

        assert_eq!(messages.len(), 2);
        assert_eq!(
            messages
                .iter()
                .map(|message| match message {
                    codex_protocol::models::ResponseItem::Message { role, content, .. } => {
                        let text = content
                            .iter()
                            .map(|item| match item {
                                ContentItem::InputText { text } => text.as_str(),
                                ContentItem::InputImage { .. }
                                | ContentItem::InputAudio { .. }
                                | ContentItem::OutputText { .. } => {
                                    panic!("expected input text content, got {item:?}")
                                }
                            })
                            .collect::<String>();
                        (role.as_str(), text)
                    }
                    other => panic!("expected developer message, got {other:?}"),
                })
                .collect::<Vec<_>>(),
            vec![
                ("developer", "first tide note".to_string()),
                ("developer", "second tide note".to_string()),
            ],
        );
    }

    #[tokio::test]
    async fn hook_lifecycle_notifications_hide_builtin_and_async_runs_but_preserve_metrics() {
        let metrics = MetricsClient::new(
            MetricsConfig::in_memory(
                "test",
                "codex-core",
                env!("CARGO_PKG_VERSION"),
                InMemoryMetricExporter::default(),
            )
            .with_runtime_reader(),
        )
        .expect("in-memory metrics client");
        let (session, mut turn_context, events) = make_session_and_context_with_rx().await;
        let turn_context_mut = Arc::get_mut(&mut turn_context).expect("single turn context ref");
        turn_context_mut.session_telemetry = turn_context_mut
            .session_telemetry
            .clone()
            .with_metrics(metrics.clone());
        let mut synchronous_run = sample_hook_run(HookRunStatus::Running, HookSource::User);
        synchronous_run.id = "synchronous-hook".to_string();
        let mut asynchronous_run = synchronous_run.clone();
        asynchronous_run.id = "asynchronous-hook".to_string();
        asynchronous_run.execution_mode = HookExecutionMode::Async;
        let mut builtin_run = synchronous_run.clone();
        builtin_run.id = "builtin-hook".to_string();
        builtin_run.builtin = true;
        builtin_run.source = HookSource::Plugin;
        builtin_run.handler_type = HookHandlerType::McpTool;

        emit_hook_started_events(
            &session,
            &turn_context,
            vec![
                builtin_run.clone(),
                asynchronous_run.clone(),
                synchronous_run.clone(),
            ],
        )
        .await;

        let started = events.try_recv().expect("synchronous hook should start");
        assert!(matches!(
            started.msg,
            codex_protocol::protocol::EventMsg::HookStarted(event)
                if event.run.id == synchronous_run.id
        ));
        assert!(events.try_recv().is_err());

        builtin_run.status = HookRunStatus::Completed;
        asynchronous_run.status = HookRunStatus::Completed;
        synchronous_run.status = HookRunStatus::Completed;
        emit_hook_completed_events(
            &session,
            &turn_context,
            vec![
                HookCompletedEvent {
                    turn_id: Some(turn_context.sub_id.clone()),
                    run: builtin_run,
                },
                HookCompletedEvent {
                    turn_id: Some(turn_context.sub_id.clone()),
                    run: asynchronous_run,
                },
                HookCompletedEvent {
                    turn_id: Some(turn_context.sub_id.clone()),
                    run: synchronous_run.clone(),
                },
            ],
        )
        .await;

        let completed = events.try_recv().expect("synchronous hook should complete");
        assert!(matches!(
            completed.msg,
            codex_protocol::protocol::EventMsg::HookCompleted(event)
                if event.run.id == synchronous_run.id
        ));
        assert!(events.try_recv().is_err());

        let snapshot = metrics.snapshot().expect("metrics snapshot");
        let counter = snapshot
            .scope_metrics()
            .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
            .find(|metric| metric.name() == HOOK_RUN_METRIC)
            .expect("hook run counter");
        let AggregatedMetrics::U64(MetricData::Sum(sum)) = counter.data() else {
            panic!("expected hook run counter");
        };
        assert_eq!(sum.data_points().map(SumDataPoint::value).sum::<u64>(), 3);

        let duration = snapshot
            .scope_metrics()
            .flat_map(opentelemetry_sdk::metrics::data::ScopeMetrics::metrics)
            .find(|metric| metric.name() == HOOK_RUN_DURATION_METRIC)
            .expect("hook run duration histogram");
        let AggregatedMetrics::F64(MetricData::Histogram(histogram)) = duration.data() else {
            panic!("expected hook run duration histogram");
        };
        assert_eq!(
            histogram
                .data_points()
                .map(HistogramDataPoint::sum)
                .sum::<f64>(),
            81.0,
        );
    }

    #[tokio::test]
    async fn hook_run_analytics_payload_uses_completed_turn_id() {
        let (_session, turn_context) = make_session_and_context().await;
        let completed = HookCompletedEvent {
            turn_id: Some("turn-from-hook".to_string()),
            run: sample_hook_run(HookRunStatus::Blocked, HookSource::Project),
        };

        let (tracking, hook) =
            hook_run_analytics_payload("thread-123".to_string(), &turn_context, &completed);

        assert_eq!(tracking.thread_id, "thread-123");
        assert_eq!(tracking.turn_id, "turn-from-hook");
        assert_eq!(tracking.model_slug, turn_context.model_info().slug);
        assert_eq!(hook.event_name, HookEventName::Stop);
        assert_eq!(hook.handler_type, HookHandlerType::Command);
        assert_eq!(hook.execution_mode, HookExecutionMode::Sync);
        assert_eq!(hook.hook_source, HookSource::Project);
        assert_eq!(hook.status, HookRunStatus::Blocked);
    }

    #[tokio::test]
    async fn hook_run_analytics_payload_falls_back_to_turn_context_id() {
        let (_session, turn_context) = make_session_and_context().await;
        let mut run = sample_hook_run(HookRunStatus::Failed, HookSource::Unknown);
        run.handler_type = HookHandlerType::Prompt;
        run.execution_mode = HookExecutionMode::Async;
        let completed = HookCompletedEvent { turn_id: None, run };

        let (tracking, hook) =
            hook_run_analytics_payload("thread-123".to_string(), &turn_context, &completed);

        assert_eq!(tracking.turn_id, turn_context.sub_id);
        assert_eq!(hook.handler_type, HookHandlerType::Prompt);
        assert_eq!(hook.execution_mode, HookExecutionMode::Async);
        assert_eq!(hook.hook_source, HookSource::Unknown);
        assert_eq!(hook.status, HookRunStatus::Failed);
    }

    #[test]
    fn hook_run_metric_tags_match_analytics_shape() {
        let mut run = sample_hook_run(HookRunStatus::Blocked, HookSource::Project);
        run.event_name = HookEventName::Notification;
        run.handler_type = HookHandlerType::McpTool;

        assert_eq!(
            hook_run_metric_tags(&run),
            [
                ("hook_name", "Notification"),
                ("source", "project"),
                ("status", "blocked"),
                ("handler_type", "mcp_tool"),
                ("execution_mode", "sync"),
            ]
        );

        let cloud_requirements =
            sample_hook_run(HookRunStatus::Blocked, HookSource::CloudRequirements);

        assert_eq!(
            hook_run_metric_tags(&cloud_requirements),
            [
                ("hook_name", "Stop"),
                ("source", "cloud_requirements"),
                ("status", "blocked"),
                ("handler_type", "command"),
                ("execution_mode", "sync"),
            ]
        );
    }

    #[test]
    fn hook_run_metric_tags_include_expanded_hook_sources() {
        let mut run = sample_hook_run(HookRunStatus::Completed, HookSource::LegacyManagedConfigMdm);
        run.execution_mode = HookExecutionMode::Async;

        assert_eq!(
            hook_run_metric_tags(&run),
            [
                ("hook_name", "Stop"),
                ("source", "legacy_managed_config_mdm"),
                ("status", "completed"),
                ("handler_type", "command"),
                ("execution_mode", "async"),
            ]
        );
    }

    fn sample_hook_run(status: HookRunStatus, source: HookSource) -> HookRunSummary {
        HookRunSummary {
            id: "stop:0:/tmp/hooks.json".to_string(),
            event_name: HookEventName::Stop,
            handler_type: HookHandlerType::Command,
            execution_mode: HookExecutionMode::Sync,
            builtin: false,
            scope: HookScope::Turn,
            source_path: test_path_buf("/tmp/hooks.json").abs().into(),
            source,
            display_order: 0,
            status,
            status_message: None,
            started_at: 10,
            completed_at: Some(37),
            duration_ms: Some(27),
            entries: Vec::new(),
        }
    }
}
