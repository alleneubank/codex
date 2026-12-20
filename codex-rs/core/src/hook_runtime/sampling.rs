//! A sampling loop keeps one request ID across retries. Each call to open a
//! response stream pairs its own hooks; transport recovery within that call
//! does not start another hook pair.

use super::emit_hook_completed_events;
use super::emit_hook_started_events;
use super::is_memory_consolidation_step;
use super::model_request_hooks_from_base;
use super::run_model_request_hooks;
use super::thread_spawn_subagent_hook_context;
use super::tool_hook_cwd;
use crate::client::OpenedModelResponse;
use crate::client_common::SamplingStream;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use codex_hooks::ModelRequestHookEvent;
use codex_hooks::ModelRequestHookInput;
use codex_hooks::ModelRequestHookOutcome;
use codex_hooks::SamplingKind;
use codex_protocol::error::Result;
use codex_protocol::protocol::HookCompletedEvent;
use codex_protocol::protocol::HookEventName;
use codex_protocol::protocol::HookExecutionMode;
use codex_protocol::protocol::HookRunStatus;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub(crate) struct SamplingRequest {
    id: Uuid,
    attempts: u32,
    kind: SamplingKind,
}

impl SamplingRequest {
    pub(crate) fn new(kind: SamplingKind) -> Self {
        Self {
            id: Uuid::new_v4(),
            attempts: 0,
            kind,
        }
    }

    pub(crate) fn open(
        &mut self,
        session: &Arc<Session>,
        step: &Arc<StepContext>,
        model: &str,
        owner_cancellation: &CancellationToken,
        send: impl Future<Output = Result<OpenedModelResponse>> + Send,
    ) -> impl Future<Output = Result<SamplingStream>> + Send {
        // Keep the transport and hook state out of the turn's cancellation and retry futures.
        Box::pin(self.open_attempt(session, step, model, owner_cancellation, send))
    }

    async fn open_attempt(
        &mut self,
        session: &Arc<Session>,
        step: &Arc<StepContext>,
        model: &str,
        owner_cancellation: &CancellationToken,
        send: impl Future<Output = Result<OpenedModelResponse>>,
    ) -> Result<SamplingStream> {
        self.attempts += 1;
        // A model switch during compaction is still an attempt on the same request.
        if self.attempts == 1
            && matches!(
                self.kind,
                SamplingKind::Sampling | SamplingKind::ForegroundCompaction
            )
        {
            session
                .services
                .model_client
                .retry_websocket_at_request_start();
        }
        let sampling_turn = match self.kind {
            SamplingKind::Sampling => Some(Arc::clone(&step.turn)),
            SamplingKind::ForegroundCompaction | SamplingKind::BackgroundCompaction => None,
        };
        let settlement = Some((Arc::clone(session), Arc::clone(&step.turn)));
        let base_hooks = if is_memory_consolidation_step(step) {
            session.hooks()
        } else {
            session.hooks_for_dispatch().await
        };
        let hooks = model_request_hooks_from_base(&base_hooks, session, step);
        let pre_mode = hooks.execution_mode_for_event(HookEventName::PreModelRequest);
        let post_mode = hooks.execution_mode_for_event(HookEventName::PostModelRequest);
        let needs_post_attempt = post_mode.is_some()
            || (!is_memory_consolidation_step(step) && base_hooks.has_admitted_plugin_hooks());
        if pre_mode.is_none() && !needs_post_attempt {
            return send.await?.deliver(&mut None, sampling_turn, settlement);
        }
        let subagent = thread_spawn_subagent_hook_context(session, &step.turn);
        let input = ModelRequestHookInput {
            lifecycle_id: uuid::Uuid::new_v4(),
            kind: self.kind,
            request_id: self.id.to_string(),
            attempt_number: self.attempts,
            session_id: session.session_id().to_string(),
            thread_id: session.thread_id().to_string(),
            turn_id: step.turn.sub_id.clone(),
            cwd: tool_hook_cwd(&step.environments, &step.turn),
            transcript_path: session.hook_transcript_path().await,
            model: model.to_owned(),
            event: ModelRequestHookEvent::PreModelRequest,
            agent_id: subagent.as_ref().map(|context| context.agent_id.clone()),
            agent_type: subagent.map(|context| context.agent_type),
        };
        // Hook input preparation may wait. Do not start a new hook pair after a stop;
        // the HTTP/WS send independently rechecks after a pre-hook has finished.
        session.check_rollout_budget()?;
        let mut attempt = needs_post_attempt.then(|| SamplingAttempt {
            owner_cancellation: owner_cancellation.clone(),
            post: Some(PostHooks {
                captured_base_hooks: Arc::clone(&base_hooks),
                step: Arc::clone(step),
                input: input.clone(),
            }),
            session: Arc::clone(session),
        });
        if pre_mode.is_some() {
            run_model_request_hooks(session, step, &hooks, input).await;
        }
        let stream = send
            .await
            .and_then(|opened| opened.deliver(&mut attempt, sampling_turn, settlement));
        if let Err(error) = &stream
            && let Some(mut attempt) = attempt
        {
            match attempt.try_start_post_hooks(ModelRequestHookEvent::failed(error)) {
                PostHooksStart::Ready => {}
                PostHooksStart::Sync(hooks) => {
                    hooks.await;
                }
                PostHooksStart::NeedsRefresh(refresh) => {
                    if let Some(hooks) = refresh.await {
                        hooks.await;
                    }
                }
            }
        }
        stream
    }
}

/// The sampling future owns the synchronous handlers. Observer-only and
/// pre-response cancellation notifications run on the session's hook executor.
struct PostHooks {
    captured_base_hooks: Arc<codex_hooks::Hooks>,
    step: Arc<StepContext>,
    input: ModelRequestHookInput,
}

impl PostHooks {
    async fn run_sync(
        mut self,
        session: Arc<Session>,
        hooks: Arc<codex_hooks::Hooks>,
        event: ModelRequestHookEvent,
    ) -> ModelRequestHookOutcome {
        let (mut done, wait) = oneshot::channel();
        self.input.event = event;
        // Dropping the waiter cancels execution while the task finishes publishing
        // lifecycle events. It must run independently of the async hook limit.
        tokio::spawn(async move {
            if done.is_closed() {
                return;
            }
            let turn = &self.step.turn;
            let runs = hooks.preview_model_request(&self.input);
            let started = Instant::now();
            emit_hook_started_events(&session, turn, runs.clone()).await;
            let mut finished: Vec<HookCompletedEvent> = Vec::new();
            let (events, outcome) = tokio::select! {
                biased;
                () = done.closed() => {
                    let completed_at = chrono::Utc::now().timestamp();
                    let duration_ms = i64::try_from(started.elapsed().as_millis()).unwrap_or(i64::MAX);
                    for mut run in runs {
                        if run.execution_mode != HookExecutionMode::Sync
                            || finished.iter().any(|event| event.run.id == run.id)
                        {
                            continue;
                        }
                        run.status = HookRunStatus::Stopped;
                        run.status_message = Some("Hook cancelled because the turn was interrupted".into());
                        run.completed_at = Some(completed_at);
                        run.duration_ms = Some(duration_ms);
                        finished.push(HookCompletedEvent {
                            turn_id: Some(turn.sub_id.clone()),
                            run,
                        });
                    }
                    (finished, ModelRequestHookOutcome::default())
                }
                events = hooks.run_model_request(self.input, |event| finished.push(event.clone())) => events,
            };
            emit_hook_completed_events(&session, turn, events).await;
            let _ = done.send(outcome);
        });
        wait.await.unwrap_or_else(|_| ModelRequestHookOutcome {
            invalid_price: Some("synchronous hook task exited without reporting its charge".into()),
            ..Default::default()
        })
    }

    fn schedule_resolved(
        mut self,
        session: Arc<Session>,
        hooks: Arc<codex_hooks::Hooks>,
        event: ModelRequestHookEvent,
    ) {
        self.input.event = event;
        Arc::clone(&hooks).schedule_async_task(async move {
            run_model_request_hooks(&session, &self.step, &hooks, self.input).await;
        });
    }

    fn schedule_cancelled(mut self, session: Arc<Session>) {
        self.input.event = ModelRequestHookEvent::cancelled();
        Arc::clone(&self.captured_base_hooks).schedule_async_task(async move {
            let resolved_base = if is_memory_consolidation_step(&self.step) {
                Arc::clone(&self.captured_base_hooks)
            } else {
                session
                    .resolve_hooks_for_snapshot(
                        Some(&self.captured_base_hooks),
                        Some(&self.step.turn.disabled_plugin_ids),
                    )
                    .await
            };
            let hooks = model_request_hooks_from_base(&resolved_base, &session, &self.step);
            if hooks
                .execution_mode_for_event(HookEventName::PostModelRequest)
                .is_some()
            {
                run_model_request_hooks(&session, &self.step, &hooks, self.input).await;
            }
        });
    }
}

pub(crate) struct SamplingAttempt {
    /// The turn owns foreground responses; the session owns speculative responses.
    pub(crate) owner_cancellation: CancellationToken,
    session: Arc<Session>,
    post: Option<PostHooks>,
}

impl Drop for SamplingAttempt {
    fn drop(&mut self) {
        if let Some(post) = self.post.take() {
            post.schedule_cancelled(Arc::clone(&self.session));
        }
    }
}

pub(crate) type SyncPostHooksFuture =
    Pin<Box<dyn Future<Output = ModelRequestHookOutcome> + Send + 'static>>;
pub(crate) type RefreshPostHooksFuture =
    Pin<Box<dyn Future<Output = Option<SyncPostHooksFuture>> + Send + 'static>>;

pub(crate) enum PostHooksStart {
    /// No PostModelRequest handler or async observer already scheduled;
    /// caller proceeds directly to settlement/release without cancellation select.
    Ready,
    /// Synchronous PostModelRequest future subject to turn/receiver cancellation.
    Sync(SyncPostHooksFuture),
    /// A pinned plugin root is stale; resolve it before deciding sync vs async/none.
    NeedsRefresh(RefreshPostHooksFuture),
}

impl SamplingAttempt {
    #[cfg(test)]
    pub(crate) fn for_test_from_base(
        session: Arc<Session>,
        step: Arc<StepContext>,
        captured_base_hooks: Arc<codex_hooks::Hooks>,
        owner_cancellation: CancellationToken,
        input: ModelRequestHookInput,
    ) -> Self {
        Self {
            owner_cancellation,
            session,
            post: Some(PostHooks {
                captured_base_hooks,
                step,
                input,
            }),
        }
    }

    /// Starts PostModelRequest handling synchronously whenever all captured plugin
    /// roots are intact (preserving production settlement and async-observer behavior
    /// across post-completion cancellation), and defers to an async refresh only when
    /// a pinned plugin root is stale.
    pub(crate) fn try_start_post_hooks(&mut self, event: ModelRequestHookEvent) -> PostHooksStart {
        let Some(post) = self.post.take() else {
            return PostHooksStart::Ready;
        };
        let session = Arc::clone(&self.session);
        let needs_refresh = !is_memory_consolidation_step(&post.step)
            && session.isolation != codex_extension_api::SessionIsolation::Explicit
            && !post.captured_base_hooks.stale_plugin_ids().is_empty();
        if !needs_refresh {
            let hooks =
                model_request_hooks_from_base(&post.captured_base_hooks, &session, &post.step);
            return match hooks.execution_mode_for_event(HookEventName::PostModelRequest) {
                None => PostHooksStart::Ready,
                Some(HookExecutionMode::Async) => {
                    post.schedule_resolved(session, hooks, event);
                    PostHooksStart::Ready
                }
                Some(HookExecutionMode::Sync) => {
                    PostHooksStart::Sync(Box::pin(post.run_sync(session, hooks, event)))
                }
            };
        }
        PostHooksStart::NeedsRefresh(Box::pin(async move {
            let resolved_base = session
                .resolve_hooks_for_snapshot(
                    Some(&post.captured_base_hooks),
                    Some(&post.step.turn.disabled_plugin_ids),
                )
                .await;
            let hooks = model_request_hooks_from_base(&resolved_base, &session, &post.step);
            match hooks.execution_mode_for_event(HookEventName::PostModelRequest)? {
                HookExecutionMode::Sync => {
                    Some(Box::pin(post.run_sync(session, hooks, event)) as SyncPostHooksFuture)
                }
                HookExecutionMode::Async => {
                    post.schedule_resolved(session, hooks, event);
                    None
                }
            }
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codex_protocol::protocol::EventMsg;

    #[tokio::test]
    async fn sync_post_model_request_refreshes_stale_plugin_root_and_shares_snapshot()
    -> anyhow::Result<()> {
        let codex_home = tempfile::tempdir()?;
        let home = codex_home.path().to_path_buf();
        let config_file = home.join(codex_config::CONFIG_TOML_FILE);
        let marker = home.join("post-model-request.log");
        let source = tempfile::tempdir()?;
        let plugin_id = codex_plugin::PluginId::parse("sample@test")?;
        let base_config =
            "[features]\nplugins = true\nhooks = true\n[plugins.\"sample@test\"]\nenabled = true\n";
        std::fs::write(&config_file, base_config)?;

        let (session, turn, rx_event) =
            crate::session::tests::make_session_and_context_with_auth_config_home_and_rx(
                codex_login::CodexAuth::from_api_key("Test API Key"),
                Vec::new(),
                &home,
                |_| {},
            )
            .await;
        let step = StepContext::for_test(Arc::clone(&turn));

        let install_and_approve = |version: &str, approve: bool| {
            let source_path = source.path().to_path_buf();
            let marker = marker.clone();
            let home = home.clone();
            let config_file = config_file.clone();
            let plugin_id = plugin_id.clone();
            let plugins_manager = Arc::clone(&session.services.plugins_manager);
            let version = version.to_string();
            async move {
                let store = codex_core_plugins::store::PluginStore::new(home.clone());
                std::fs::create_dir_all(source_path.join(".codex-plugin"))?;
                std::fs::create_dir_all(source_path.join("hooks"))?;
                std::fs::write(
                    source_path.join(".codex-plugin/plugin.json"),
                    format!(r#"{{"name":"sample","version":"{version}"}}"#),
                )?;
                std::fs::write(
                    source_path.join("hooks/post_model.py"),
                    format!(
                        "from pathlib import Path\nwith Path(r\"{}\").open(\"a\", encoding=\"utf-8\") as f:\n    f.write(\"{version}\\n\")\n",
                        marker.display()
                    ),
                )?;
                std::fs::write(
                    source_path.join("hooks/hooks.json"),
                    r#"{
  "hooks": {
    "PostModelRequest": [{
      "hooks": [{
        "type": "command",
        "command": "python3 ${PLUGIN_ROOT}/hooks/post_model.py"
      }]
    }]
  }
}"#,
                )?;
                store.install(
                    codex_utils_absolute_path::AbsolutePathBuf::try_from(source_path)?,
                    plugin_id,
                )?;
                if approve {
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
                        let (decl, content) =
                            hook.current_hash.split_once('/').expect("plugin hash");
                        let escaped_key = serde_json::to_string(&hook.key)?;
                        body.push_str(&format!(
                            "\n[hooks.state.{escaped_key}]\ntrusted_hash = \"{decl}\"\ntrusted_content_hash = \"{content}\"\n"
                        ));
                    }
                    std::fs::write(&config_file, body)?;
                }
                anyhow::Ok(())
            }
        };

        // Install and approve 1.0.0 with synchronous PostModelRequest hook.
        install_and_approve("1.0.0", /*approve*/ true).await?;
        session.reload_user_config_layer().await;

        let captured_base_hooks = session.hooks_for_dispatch().await;
        let captured_hooks = model_request_hooks_from_base(&captured_base_hooks, &session, &step);
        assert_eq!(
            captured_hooks.execution_mode_for_event(HookEventName::PostModelRequest),
            Some(HookExecutionMode::Sync)
        );
        let input = ModelRequestHookInput {
            lifecycle_id: Uuid::new_v4(),
            kind: SamplingKind::Sampling,
            request_id: "req-1".to_string(),
            attempt_number: 1,
            session_id: session.session_id().to_string(),
            thread_id: session.thread_id().to_string(),
            turn_id: turn.sub_id.clone(),
            cwd: tool_hook_cwd(&step.environments, &turn),
            transcript_path: None,
            model: "gpt-test".to_string(),
            event: ModelRequestHookEvent::PreModelRequest,
            agent_id: None,
            agent_type: None,
        };
        let mut attempt = SamplingAttempt {
            owner_cancellation: CancellationToken::new(),
            session: Arc::clone(&session),
            post: Some(PostHooks {
                captured_base_hooks,
                step: Arc::clone(&step),
                input: input.clone(),
            }),
        };

        // Mid-stream trusted upgrade 1.0.0 -> 2.0.0 before PostHooks::run_sync runs.
        install_and_approve("2.0.0", /*approve*/ true).await?;
        let PostHooksStart::NeedsRefresh(refresh) = attempt.try_start_post_hooks(
            ModelRequestHookEvent::completed("resp-1", /*token_usage*/ None),
        ) else {
            panic!("expected NeedsRefresh for stale plugin root");
        };
        let _outcome = refresh.await.expect("sync post hooks future").await;

        let mut started_event = None;
        let mut completed_event = None;
        while let Ok(event) = rx_event.try_recv() {
            match event.msg {
                EventMsg::HookStarted(ev) => started_event = Some(ev),
                EventMsg::HookCompleted(ev) => completed_event = Some(ev),
                _ => {}
            }
        }
        let started = started_event.expect("HookStarted emitted");
        let completed = completed_event.expect("HookCompleted emitted");
        assert_eq!(started.run.id, completed.run.id);
        assert!(
            started.run.source_path.to_string().contains("2.0.0"),
            "preview must use refreshed 2.0.0 snapshot: {}",
            started.run.source_path
        );
        assert_eq!(completed.run.status, HookRunStatus::Completed);
        assert_eq!(std::fs::read_to_string(&marker)?, "2.0.0\n");

        // Mid-stream untrusted upgrade 2.0.0 -> 3.0.0: fails closed, 3.0.0 does not run.
        let captured_v2 = session.hooks_for_dispatch().await;
        let mut attempt2 = SamplingAttempt {
            owner_cancellation: CancellationToken::new(),
            session: Arc::clone(&session),
            post: Some(PostHooks {
                captured_base_hooks: captured_v2,
                step: Arc::clone(&step),
                input,
            }),
        };
        install_and_approve("3.0.0", /*approve*/ false).await?;
        let PostHooksStart::NeedsRefresh(refresh2) = attempt2.try_start_post_hooks(
            ModelRequestHookEvent::completed("resp-2", /*token_usage*/ None),
        ) else {
            panic!("expected NeedsRefresh for stale plugin root");
        };
        let _outcome2 = refresh2.await.expect("sync post hooks future").await;
        let mut completed2 = None;
        while let Ok(event) = rx_event.try_recv() {
            if let EventMsg::HookCompleted(ev) = event.msg {
                completed2 = Some(ev);
            }
        }
        let completed2 = completed2.expect("HookCompleted emitted for untrusted failure");
        assert_eq!(completed2.run.status, HookRunStatus::Failed);
        assert_eq!(std::fs::read_to_string(&marker)?, "2.0.0\n");
        Ok(())
    }
}
