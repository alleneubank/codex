//! Settles completed responses and releases output according to the configured processing mode.

use crate::client_common::ChargePosting;
use crate::client_common::ResponseEvent;
use crate::client_common::SamplingEvent;
use crate::client_common::SamplingOutput;
use crate::client_common::sampling_output;
use crate::hook_runtime::sampling::PostHooksStart;
use crate::hook_runtime::sampling::SamplingAttempt;
use codex_api::ApiError;
use codex_hooks::ModelRequestHookEvent;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::error::Result;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use tokio::sync::mpsc;

const MAX_BUFFERED_EVENTS: usize = 65_535;

#[derive(Default)]
pub(super) struct ResponseDelivery {
    attempt: Option<SamplingAttempt>,
    held: Vec<ResponseEvent>,
    wait_for_output: bool,
    pub(super) settlement_started: Arc<AtomicBool>,
    settlement: Option<(
        Arc<crate::session::session::Session>,
        Arc<crate::session::turn_context::TurnContext>,
    )>,
}

impl ResponseDelivery {
    pub(super) fn new(
        attempt: &mut Option<SamplingAttempt>,
        settlement: Option<(
            Arc<crate::session::session::Session>,
            Arc<crate::session::turn_context::TurnContext>,
        )>,
        wait_for_output: bool,
    ) -> Self {
        Self {
            attempt: attempt.take(),
            held: Vec::new(),
            wait_for_output,
            settlement_started: Default::default(),
            settlement,
        }
    }

    pub(super) fn would_overflow(
        &self,
        event: &std::result::Result<ResponseEvent, ApiError>,
    ) -> bool {
        self.held.len() >= MAX_BUFFERED_EVENTS && event.as_ref().is_ok_and(|item| self.holds(item))
    }

    fn holds(&self, item: &ResponseEvent) -> bool {
        if self.wait_for_output && matches!(sampling_output(item), SamplingOutput::Provisional) {
            return true;
        }
        !matches!(
            item,
            ResponseEvent::Completed { .. } | ResponseEvent::SafetyBuffering(_)
        ) && self.settlement.as_ref().is_some_and(|(_, turn)| {
            turn.config.response_process_mode
                == codex_config::config_toml::ResponseProcessMode::AfterCompleteResponse
        })
    }

    /// Return false when the turn has stopped receiving this attempt's output.
    pub(super) async fn send_or_hold(
        &mut self,
        event: Result<ResponseEvent>,
        tx: &mpsc::Sender<SamplingEvent>,
    ) -> bool {
        let passthrough =
            self.attempt.is_none() && self.settlement.is_none() && !self.wait_for_output;
        if passthrough {
            return tx.send(event.into()).await.is_ok();
        }
        let report = match &event {
            Ok(ResponseEvent::Completed {
                response_id,
                token_usage,
                ..
            }) => ModelRequestHookEvent::completed(response_id, token_usage.as_ref()),
            Err(error) => ModelRequestHookEvent::failed(error),
            Ok(item) if self.holds(item) => {
                if let Ok(item) = event {
                    self.held.push(item);
                }
                return true;
            }
            Ok(item) => {
                if self.wait_for_output && matches!(sampling_output(item), SamplingOutput::Accepted)
                {
                    self.wait_for_output = false;
                    if !self.release_held(tx).await {
                        return false;
                    }
                }
                return tx.send(event.into()).await.is_ok();
            }
        };
        let hooks = if let Some(attempt) = self.attempt.as_mut() {
            let owner = attempt.owner_cancellation.clone();
            match attempt.try_start_post_hooks(report) {
                PostHooksStart::Ready => None,
                PostHooksStart::Sync(hooks) => Some((owner, hooks)),
                PostHooksStart::NeedsRefresh(refresh) => refresh.await.map(|hooks| (owner, hooks)),
            }
        } else {
            None
        };
        let hook_output = if let Some((owner, hooks)) = hooks {
            tokio::select! {
                biased;
                () = tx.closed() => return false,
                () = owner.cancelled() => return false,
                output = hooks => output,
            }
        } else {
            Default::default()
        };
        self.attempt = None;
        let terminal = SamplingEvent {
            event,
            hook_output: crate::client_common::SamplingCharge {
                hooks: hook_output,
                ..Default::default()
            },
        };
        let released = self.release(terminal, tx).await;
        match released {
            Ok(delivered) => delivered,
            Err(error) => tx.send(Err(error).into()).await.is_ok(),
        }
    }

    async fn release(
        &mut self,
        mut terminal: SamplingEvent,
        tx: &mpsc::Sender<SamplingEvent>,
    ) -> Result<bool> {
        if self.settlement.is_some()
            && matches!(terminal.event, Ok(ResponseEvent::Completed { .. }))
        {
            self.settlement_started.store(true, Ordering::Release);
        }
        if let Some((session, turn)) = &self.settlement
            && let Ok(ResponseEvent::Completed { token_usage, .. }) = &terminal.event
        {
            let mut usage = crate::client_common::SamplingUsage {
                provider: token_usage.clone(),
                charge: std::mem::take(&mut terminal.hook_output),
            };
            usage.charge.posting = match session
                .record_rollout_budget_usage(&turn.sub_id, &usage)
                .await
            {
                Ok(()) => ChargePosting::Posted,
                Err(error)
                    if matches!(error.details(), CodexErrorDetails::SessionBudgetExceeded) =>
                {
                    ChargePosting::PostedTurnExhausted
                }
                Err(error) => return Err(error),
            };
            terminal.hook_output = usage.charge;
        }
        if terminal.event.is_ok() && !self.release_held(tx).await {
            return Ok(false);
        }
        Ok(tx.send(terminal).await.is_ok())
    }

    async fn release_held(&mut self, tx: &mpsc::Sender<SamplingEvent>) -> bool {
        for item in std::mem::take(&mut self.held) {
            if tx.send(Ok(item).into()).await.is_err() {
                return false;
            }
        }
        true
    }

    pub(super) async fn finish_eof(&mut self, tx: &mpsc::Sender<SamplingEvent>) {
        let Some(mut attempt) = self.attempt.take() else {
            return;
        };
        let owner = attempt.owner_cancellation.clone();
        let hooks = match attempt.try_start_post_hooks(ModelRequestHookEvent::failed(
            &CodexErr::Stream("stream closed before response.completed".into()),
        )) {
            PostHooksStart::Ready => None,
            PostHooksStart::Sync(hooks) => Some(hooks),
            PostHooksStart::NeedsRefresh(refresh) => refresh.await,
        };
        if let Some(hooks) = hooks {
            tokio::select! {
                biased;
                () = tx.closed() => {}
                () = owner.cancelled() => {}
                _ = hooks => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::host::AgentUsageAccounting;
    use crate::agent::host::AgentUsageReport;
    use crate::agent::host::UsageAccountingDecision;
    use crate::session::step_context::StepContext;
    use codex_hooks::ModelRequestHookEvent;
    use codex_hooks::ModelRequestHookInput;
    use codex_hooks::SamplingKind;
    use codex_protocol::protocol::TokenUsage;
    use std::sync::Mutex;
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    struct TestUsageAccounting {
        reports: Mutex<Vec<AgentUsageReport>>,
    }

    impl crate::AgentTurnAdmission for TestUsageAccounting {
        fn admit_turn(
            &self,
            _: crate::AgentTurnAdmissionRequest,
        ) -> futures::future::BoxFuture<'_, Result<crate::AgentExecutionGuard>> {
            Box::pin(async { Ok(crate::AgentExecutionGuard::new(())) })
        }
    }

    impl AgentUsageAccounting for TestUsageAccounting {
        fn report_usage(
            &self,
            report: AgentUsageReport,
        ) -> futures::future::BoxFuture<'_, Result<UsageAccountingDecision>> {
            self.reports.lock().unwrap().push(report);
            Box::pin(async { Ok(UsageAccountingDecision::Continue) })
        }
    }

    #[test_case::test_case(false, true; "intact stop-only plugin owner cancelled")]
    #[test_case::test_case(false, false; "intact stop-only plugin receiver closed")]
    #[test_case::test_case(true, true; "intact async observer owner cancelled")]
    #[test_case::test_case(true, false; "intact async observer receiver closed")]
    #[tokio::test]
    async fn post_completion_cancellation_preserves_usage_and_async_observer_with_intact_roots(
        with_async_observer: bool,
        cancel_owner: bool,
    ) -> anyhow::Result<()> {
        let codex_home = tempfile::tempdir()?;
        let home = codex_home.path().to_path_buf();
        let config_file = home.join(codex_config::CONFIG_TOML_FILE);
        let observer_log = home.join("async-observer.jsonl");
        let source = tempfile::tempdir()?;
        let plugin_id = codex_plugin::PluginId::parse("sample@test")?;
        let base_config = "[features]\nplugins = true\ncodex_hooks = true\n[plugins.\"sample@test\"]\nenabled = true\n";
        std::fs::write(&config_file, base_config)?;

        std::fs::create_dir_all(source.path().join(".codex-plugin"))?;
        std::fs::create_dir_all(source.path().join("hooks"))?;
        std::fs::write(
            source.path().join(".codex-plugin/plugin.json"),
            r#"{"name":"sample","version":"1.0.0"}"#,
        )?;
        std::fs::write(
            source.path().join("hooks/obs.py"),
            format!(
                "import json, sys\nfrom pathlib import Path\npayload = json.load(sys.stdin)\nwith Path(r\"{}\").open(\"a\", encoding=\"utf-8\") as f:\n    f.write(json.dumps(payload) + \"\\n\")\n",
                observer_log.display()
            ),
        )?;
        let hooks_json = if with_async_observer {
            r#"{"hooks":{"PostModelRequest":[{"hooks":[{"type":"command","command":"python3 ${PLUGIN_ROOT}/hooks/obs.py","async":true}]}]}}"#
        } else {
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"python3 ${PLUGIN_ROOT}/hooks/obs.py"}]}]}}"#
        };
        std::fs::write(source.path().join("hooks/hooks.json"), hooks_json)?;
        let _install_result = codex_core_plugins::store::PluginStore::new(home.clone()).install(
            codex_utils_absolute_path::AbsolutePathBuf::try_from(source.path().to_path_buf())?,
            plugin_id,
        )?;
        let (mut session, turn, _rx_event) =
            crate::session::tests::make_session_and_context_with_auth_config_home_and_rx(
                codex_login::CodexAuth::from_api_key("Test API Key"),
                Vec::new(),
                &home,
                |config| {
                    let _ = config.features.enable(codex_features::Feature::Plugins);
                    let _ = config.features.enable(codex_features::Feature::CodexHooks);
                },
            )
            .await;
        let cfg = crate::config::ConfigBuilder::without_managed_config_for_tests()
            .codex_home(home.clone())
            .build()
            .await?;
        let outcome = session
            .services
            .plugins_manager
            .plugins_for_config(&cfg.plugins_config_input())
            .await;
        let listed = codex_hooks::list_hooks(codex_hooks::HooksConfig {
            feature_enabled: true,
            plugin_hook_sources: outcome.effective_plugin_hook_sources(),
            ..Default::default()
        });
        assert!(
            !listed.hooks.is_empty(),
            "expected plugin hook to be discovered before session startup"
        );
        let mut body = String::from(base_config);
        for hook in listed.hooks {
            let (decl, content) = hook.current_hash.split_once('/').expect("plugin hash");
            let escaped_key = serde_json::to_string(&hook.key)?;
            body.push_str(&format!(
                "\n[hooks.state.{escaped_key}]\ntrusted_hash = \"{decl}\"\ntrusted_content_hash = \"{content}\"\n"
            ));
        }
        std::fs::write(&config_file, body)?;
        let accounting = Arc::new(TestUsageAccounting {
            reports: Mutex::new(Vec::new()),
        });
        {
            let data = &session.services.thread_extension_data;
            data.insert(crate::AgentRuntimeOwnership::Host);
            data.insert(Arc::clone(&accounting) as Arc<dyn crate::AgentTurnAdmission>);
            data.insert(Arc::clone(&accounting) as Arc<dyn AgentUsageAccounting>);
            let runtime = crate::agent::host::AgentRuntimeServices::from_extensions(data)
                .expect("valid host accounting");
            Arc::get_mut(&mut session)
                .expect("unique session")
                .agent_runtime = runtime;
        }

        let step = StepContext::for_test(Arc::clone(&turn));
        let owner = CancellationToken::new();
        session.reload_user_config_layer().await;
        let captured_base = session.hooks_for_dispatch().await;
        assert_eq!(
            captured_base.execution_mode_for_event(
                codex_protocol::protocol::HookEventName::PostModelRequest
            ),
            if with_async_observer {
                Some(codex_protocol::protocol::HookExecutionMode::Async)
            } else {
                None
            },
            "fixture must load the expected PostModelRequest execution mode"
        );
        let input = ModelRequestHookInput {
            lifecycle_id: Uuid::new_v4(),
            kind: SamplingKind::Sampling,
            request_id: "req-b2".to_string(),
            attempt_number: 1,
            session_id: session.session_id().to_string(),
            thread_id: session.thread_id().to_string(),
            turn_id: turn.sub_id.clone(),
            #[allow(deprecated)]
            cwd: turn.cwd.clone(),
            transcript_path: None,
            model: "gpt-test".to_string(),
            event: ModelRequestHookEvent::PreModelRequest,
            agent_id: None,
            agent_type: None,
        };
        let mut attempt = Some(SamplingAttempt::for_test_from_base(
            Arc::clone(&session),
            step,
            captured_base,
            owner.clone(),
            input,
        ));
        let mut delivery = ResponseDelivery::new(
            &mut attempt,
            Some((Arc::clone(&session), Arc::clone(&turn))),
            /*wait_for_output*/ false,
        );
        let (tx, rx) = mpsc::channel(4);

        // Barrier between provider completion and terminal delivery: cancel owner or close receiver.
        if cancel_owner {
            owner.cancel();
        } else {
            drop(rx);
        }

        let usage = TokenUsage {
            input_tokens: 10,
            cached_input_tokens: 0,
            output_tokens: 5,
            reasoning_output_tokens: 0,
            total_tokens: 15,
            ..Default::default()
        };
        let _ = delivery
            .send_or_hold(
                Ok(ResponseEvent::Completed {
                    response_id: "resp-completed".to_string(),
                    token_usage: Some(usage),
                    engine_timing: None,
                    usage_metadata: None,
                    reasoning_removals: None,
                    end_turn: None,
                }),
                &tx,
            )
            .await;

        assert!(
            delivery.settlement_started.load(Ordering::Acquire),
            "intact non-sync completion must settle provider usage even when cancelled/closed after completion"
        );
        {
            let reports = accounting.reports.lock().unwrap();
            assert_eq!(
                reports.len(),
                1,
                "expected exactly one provider usage report: {reports:?}"
            );
            assert_eq!(reports[0].usage.as_ref().map(|u| u.total_tokens), Some(15));
            assert_eq!(reports[0].additional_budget_units, 0.0);
        }
        if with_async_observer {
            // First barrier joins the scheduled dispatch wrapper; second joins the async command itself.
            session.hooks().wait_for_async_hooks().await;
            session.hooks().wait_for_async_hooks().await;
            let raw = std::fs::read_to_string(&observer_log)
                .expect("async PostModelRequest observer must have executed");
            let lines: Vec<serde_json::Value> = raw
                .lines()
                .map(|line| serde_json::from_str(line).expect("json"))
                .collect();
            assert_eq!(
                lines.len(),
                1,
                "expected exactly one observer event: {lines:?}"
            );
            assert_eq!(
                lines[0]["status"], "completed",
                "async observer must receive completed event, not cancelled: {lines:?}"
            );
            assert_eq!(lines[0]["response_id"], "resp-completed");
            assert_eq!(lines[0]["token_usage"]["total_tokens"], 15);
        }
        Ok(())
    }
}
