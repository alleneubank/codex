use super::session_lifecycle_requests::recorded_params;
use super::*;
use crate::app::session_lifecycle::FreshSessionStart;
use codex_arg0::Arg0DispatchPaths;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS;
use pretty_assertions::assert_eq;

fn read_only_selection() -> PermissionProfileSelection {
    PermissionProfileSelection {
        profile_id: ":read-only".to_string(),
        approval_policy: Some(AskForApproval::OnRequest),
        approvals_reviewer: Some(ApprovalsReviewer::User),
        display_label: "Read Only".to_string(),
    }
}

fn full_access_selection() -> PermissionProfileSelection {
    PermissionProfileSelection {
        profile_id: BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS.to_string(),
        approval_policy: Some(AskForApproval::Never),
        approvals_reviewer: Some(ApprovalsReviewer::User),
        display_label: "Full Access".to_string(),
    }
}

struct ConfirmedPermissionShortcutCase {
    selection: PermissionProfileSelection,
    expected_profile: PermissionProfile,
    expected_sandbox_policy: codex_app_server_protocol::SandboxPolicy,
}

async fn assert_permission_shortcut_confirms_without_persisting(
    case: ConfirmedPermissionShortcutCase,
) -> Result<String> {
    let expected_profile_id = case.selection.profile_id.clone();
    let expected_approval = case
        .selection
        .approval_policy
        .expect("built-in shortcut approval policy");
    let expected_reviewer = case
        .selection
        .approvals_reviewer
        .expect("built-in shortcut approvals reviewer");
    let expected_app_reviewer: codex_app_server_protocol::ApprovalsReviewer =
        expected_reviewer.into();
    let (mut app, mut events, _op_rx) = make_test_app_with_channels().await;
    let codex_home = tempdir()?;
    app.config.codex_home = codex_home.path().to_path_buf().abs();
    app.config
        .permissions
        .set_permission_profile_from_session_snapshot(PermissionProfileSnapshot::active(
            PermissionProfile::workspace_write(),
            ActivePermissionProfile::new(":workspace"),
        ))?;
    let config_path = codex_home.path().join("config.toml");
    let contents = "approvals_reviewer = \"auto_review\"\n";
    std::fs::write(&config_path, contents)?;
    let mut app_server = start_config_write_test_app_server(&app).await?;
    let backend = app_server.backend_id();
    app.bind_test_backend(backend);
    let started = app_server.start_thread(&app.config).await?;
    let thread_id = started.session.thread_id;
    app.configure_test_session_quiet(started.session.clone());
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;
    let contents = std::fs::read_to_string(&config_path)?;
    while events.try_recv().is_ok() {}

    let before = RuntimePermissionProfileOverride::from_config(app.chat_widget.config_ref());
    let defaults = RuntimePermissionProfileOverride::from_config(&app.config);
    let before_reviewer = app.config.approvals_reviewer;
    app.apply_permission_shortcut(&mut app_server, Some(backend), thread_id, case.selection)
        .await;

    assert_eq!(
        RuntimePermissionProfileOverride::from_config(app.chat_widget.config_ref()),
        before
    );
    assert_eq!(app.config.approvals_reviewer, before_reviewer);
    assert_eq!(
        app.threads.overview.requested_permission_profiles[&thread_id]
            .selection()
            .profile_id,
        expected_profile_id
    );
    let requested_message = next_history_message(&mut events);

    let notification = next_thread_settings_updated(&mut app_server, thread_id).await;
    let settings = notification.thread_settings.clone();
    app.enqueue_thread_notification(
        thread_id,
        ServerNotification::ThreadSettingsUpdated(notification),
    )
    .await?;
    assert!(!app.threads.pending_server_profiles.contains_key(&thread_id));
    let widget_config = app.chat_widget.config_ref();
    let permissions = &widget_config.permissions;
    assert_eq!(
        (
            settings.approval_policy,
            settings.approvals_reviewer,
            settings.sandbox_policy,
            settings.active_permission_profile,
            widget_config.approvals_reviewer,
            AskForApproval::from(permissions.approval_policy.value()),
            permissions.permission_profile().clone(),
            permissions.active_permission_profile(),
        ),
        (
            expected_approval,
            expected_app_reviewer,
            case.expected_sandbox_policy,
            Some(codex_app_server_protocol::ActivePermissionProfile {
                id: expected_profile_id.clone(),
                extends: None,
            }),
            expected_reviewer,
            expected_approval,
            case.expected_profile,
            Some(ActivePermissionProfile::new(expected_profile_id)),
        )
    );
    assert_eq!(app.config.approvals_reviewer, before_reviewer);
    assert_eq!(
        RuntimePermissionProfileOverride::from_config(&app.config),
        defaults
    );
    assert!(
        !app.threads
            .overview
            .requested_permission_profiles
            .contains_key(&thread_id)
    );
    assert_eq!(std::fs::read_to_string(config_path)?, contents);
    while let Ok(event) = events.try_recv() {
        assert!(
            matches!(
                event,
                AppEvent::RefreshPluginMentions | AppEvent::SettingsSelectionSettled
            ),
            "must not queue another update or config write: {event:?}"
        );
    }
    app_server.shutdown().await?;
    Ok(requested_message)
}

#[tokio::test]
async fn permission_shortcut_rejections_leave_state_unchanged() -> Result<()> {
    for experimental_api in [false, true] {
        let (mut app, mut events, _op_rx) = make_test_app_with_channels().await;
        let thread_id = ThreadId::new();
        app.configure_test_thread_quiet(thread_id);
        let original = RuntimePermissionProfileOverride::from_config(app.chat_widget.config_ref());
        let original_reviewer = app.config.approvals_reviewer;
        let client = crate::start_embedded_app_server_with(
            Arg0DispatchPaths::default(),
            app.config.clone(),
            Vec::new(),
            LoaderOverrides::without_managed_config_for_tests(),
            /*strict_config*/ false,
            CloudConfigBundleLoader::default(),
            codex_feedback::CodexFeedback::new(),
            /*log_db*/ None,
            /*state_db*/ None,
            Arc::clone(&app.environment_manager),
            Default::default(),
            |mut args| {
                args.experimental_api = experimental_api;
                codex_app_server_client::InProcessAppServerClient::start(args)
            },
        )
        .await?;
        let mut app_server = AppServerSession::new(
            crate::backend_id::BackendId::new(),
            codex_app_server_client::AppServerClient::InProcess(client),
            crate::app_server_session::ThreadParamsMode::Embedded,
        );
        let backend = app_server.backend_id();
        app.bind_test_backend(backend);
        app.bind_thread_view(Some(thread_id));
        while events.try_recv().is_ok() {}
        let transcript_len = app.transcript_cells.len();
        // Backend services can report the same thread ID. Confirmation belongs to the
        // service that supplied the choices.
        app.apply_permission_shortcut(
            &mut app_server,
            Some(crate::backend_id::BackendId::new()),
            thread_id,
            read_only_selection(),
        )
        .await;
        app.apply_permission_shortcut(
            &mut app_server,
            /*backend*/ None,
            thread_id,
            read_only_selection(),
        )
        .await;
        app.apply_permission_shortcut(
            &mut app_server,
            Some(backend),
            ThreadId::new(),
            read_only_selection(),
        )
        .await;
        assert_eq!(app.transcript_cells.len(), transcript_len);
        assert!(events.try_recv().is_err());
        app.apply_permission_shortcut(
            &mut app_server,
            Some(backend),
            thread_id,
            read_only_selection(),
        )
        .await;
        assert_eq!(
            RuntimePermissionProfileOverride::from_config(app.chat_widget.config_ref()),
            original
        );
        assert_eq!(app.config.approvals_reviewer, original_reviewer);
        insta::assert_snapshot!(
            if experimental_api {
                "permission_shortcut_server_error"
            } else {
                "permission_shortcut_unsupported"
            },
            next_history_message(&mut events).replace(&thread_id.to_string(), "<THREAD_ID>")
        );
        assert!(events.try_recv().is_err());
        app_server.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn permission_shortcut_confirms_without_persisting() -> Result<()> {
    let history =
        assert_permission_shortcut_confirms_without_persisting(ConfirmedPermissionShortcutCase {
            selection: read_only_selection(),
            expected_profile: PermissionProfile::read_only(),
            expected_sandbox_policy: codex_app_server_protocol::SandboxPolicy::ReadOnly {
                network_access: false,
            },
        })
        .await?;
    insta::assert_snapshot!(history, @"• Permission selection requested: Read Only");
    Ok(())
}

#[tokio::test]
async fn permission_shortcut_full_access_confirms_without_persisting() -> Result<()> {
    let history =
        assert_permission_shortcut_confirms_without_persisting(ConfirmedPermissionShortcutCase {
            selection: full_access_selection(),
            expected_profile: PermissionProfile::Disabled,
            expected_sandbox_policy: codex_app_server_protocol::SandboxPolicy::DangerFullAccess,
        })
        .await?;
    insta::assert_snapshot!(history, @"• Permission selection requested: Full Access");
    Ok(())
}

#[tokio::test]
async fn picker_reselects_current_mode_after_confirmed_and_pending_shortcuts() -> Result<()> {
    let mut app = make_test_app().await;
    let mut server = start_config_write_test_app_server(&app).await?;
    let backend = server.backend_id();
    app.bind_test_backend(backend);
    let started = server.start_thread(&app.config).await?;
    let thread_id = started.session.thread_id;
    app.enqueue_primary_thread_session(started.session, started.turns)
        .await?;

    app.select_permission_profile(&mut server, full_access_selection())
        .await;
    let settings = next_thread_settings_updated(&mut server, thread_id).await;
    app.enqueue_thread_notification(
        thread_id,
        ServerNotification::ThreadSettingsUpdated(settings),
    )
    .await?;

    app.apply_permission_shortcut(&mut server, Some(backend), thread_id, read_only_selection())
        .await;
    let settings = next_thread_settings_updated(&mut server, thread_id).await;
    app.enqueue_thread_notification(
        thread_id,
        ServerNotification::ThreadSettingsUpdated(settings),
    )
    .await?;

    let carry_forward_profile = |app: &App| {
        app.runtime_permission_profile_override
            .as_ref()
            .and_then(|profile| profile.active_permission_profile.as_ref())
            .map(|profile| profile.id.clone())
    };
    assert_eq!(
        carry_forward_profile(&app).as_deref(),
        Some(BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS)
    );

    app.select_permission_profile(&mut server, read_only_selection())
        .await;
    assert_eq!(carry_forward_profile(&app).as_deref(), Some(":read-only"));

    app.apply_permission_shortcut(
        &mut server,
        Some(backend),
        thread_id,
        full_access_selection(),
    )
    .await;
    // Hold the old notification until the next picker choice has been accepted.
    let shortcut_settings = next_thread_settings_updated(&mut server, thread_id).await;
    app.select_permission_profile(&mut server, read_only_selection())
        .await;
    let picker_settings = next_thread_settings_updated(&mut server, thread_id).await;

    app.enqueue_thread_notification(
        thread_id,
        ServerNotification::ThreadSettingsUpdated(shortcut_settings),
    )
    .await?;
    assert_eq!(carry_forward_profile(&app).as_deref(), Some(":read-only"));
    app.enqueue_thread_notification(
        thread_id,
        ServerNotification::ThreadSettingsUpdated(picker_settings),
    )
    .await?;
    assert_eq!(carry_forward_profile(&app).as_deref(), Some(":read-only"));
    assert!(app.permission_selection_matches_widget(&read_only_selection()));
    assert_eq!(
        app.threads
            .overview
            .selected_permission_profiles
            .get(&thread_id)
            .map(String::as_str),
        Some(":read-only")
    );
    server.shutdown().await?;
    Ok(())
}

/// A fork starts from its parent's picker choice. A shortcut's elevation stays on the parent.
#[tokio::test]
async fn forks_inherit_picker_full_access_but_not_shortcut_full_access() -> Result<()> {
    for from_picker in [false, true] {
        let (mut app, mut events, _ops) = make_test_app_with_channels().await;
        app.config.ephemeral = false;
        app.config
            .permissions
            .approval_policy
            .set(AskForApproval::OnRequest.to_core())?;
        app.config
            .permissions
            .set_permission_profile_from_session_snapshot(PermissionProfileSnapshot::active(
                PermissionProfile::workspace_write(),
                ActivePermissionProfile::new(":workspace"),
            ))?;
        let mut server = start_config_write_test_app_server(&app).await?;
        let backend = server.backend_id();
        app.bind_test_backend(backend);
        let started = server.start_thread(&app.config).await?;
        let parent = started.session.thread_id;
        app.enqueue_primary_thread_session(started.session, started.turns)
            .await?;
        server.thread_inject_items(parent, vec![serde_json::from_value(serde_json::json!({
            "type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "saved history"}]
        }))?]).await?;
        if from_picker {
            app.select_permission_profile(&mut server, full_access_selection())
                .await;
        } else {
            app.apply_permission_shortcut(
                &mut server,
                Some(backend),
                parent,
                full_access_selection(),
            )
            .await;
        }
        let settings = next_thread_settings_updated(&mut server, parent).await;
        app.enqueue_thread_notification(
            parent,
            ServerNotification::ThreadSettingsUpdated(settings),
        )
        .await?;
        assert!(app.permission_selection_matches_widget(&full_access_selection()));
        while events.try_recv().is_ok() {}

        let mut tui = crate::tui::test_support::make_test_tui()?;
        Box::pin(app.handle_event(
            &mut tui,
            &mut server,
            AppEvent::ForkCurrentSession { name: None },
        ))
        .await?;
        let child = app.chat_widget.thread_id().expect("forked thread");
        assert_ne!(child, parent);
        let child_session = app.root_session().await.expect("forked session");
        let (expected_profile, expected_approval) = if from_picker {
            (
                BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS,
                AskForApproval::Never,
            )
        } else {
            (":workspace", AskForApproval::OnRequest)
        };
        assert_eq!(
            (
                child_session
                    .active_permission_profile
                    .map(|profile| profile.id),
                child_session.approval_policy,
                app.chat_widget
                    .config_ref()
                    .permissions
                    .active_permission_profile()
                    .map(|profile| profile.id),
            ),
            (
                Some(expected_profile.to_string()),
                expected_approval,
                Some(expected_profile.to_string()),
            ),
            "from_picker={from_picker}"
        );
        server.shutdown().await?;
    }
    Ok(())
}

/// A shortcut waits for an unsettled picker choice, and new threads keep that choice.
///
/// The picker's reviewer differs from the shortcut's, so the requests show which one a child got.
#[tokio::test]
async fn children_keep_an_unsettled_picker_choice_that_a_shortcut_follows() -> Result<()> {
    let picker = PermissionProfileSelection {
        approvals_reviewer: Some(ApprovalsReviewer::AutoReview),
        ..read_only_selection()
    };
    for fork in [true, false] {
        for confirm_shortcut in [true, false] {
            let case = format!("fork={fork} confirm_shortcut={confirm_shortcut}");
            let (mut app, mut events, _ops) = make_test_app_with_channels().await;
            app.config.ephemeral = false;
            app.config
                .permissions
                .approval_policy
                .set(AskForApproval::OnRequest.to_core())?;
            app.config
                .permissions
                .set_permission_profile_from_session_snapshot(PermissionProfileSnapshot::active(
                    PermissionProfile::workspace_write(),
                    ActivePermissionProfile::new(":workspace"),
                ))?;
            let (mut server, requests, proxy) =
                super::session_lifecycle_requests::start_recording_app_server(
                    &app.config,
                    /*blocked_thread_list*/ None,
                    /*failed_thread_name*/ None,
                )
                .await?;
            let backend = server.backend_id();
            app.bind_test_backend(backend);
            let started = server.start_thread(&app.config).await?;
            let parent = started.session.thread_id;
            app.enqueue_primary_thread_session(started.session, started.turns)
                .await?;
            server.thread_inject_items(parent, vec![serde_json::from_value(serde_json::json!({
                "type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "saved history"}]
            }))?]).await?;

            app.select_permission_profile(&mut server, picker.clone())
                .await;
            let picker_settings = next_thread_settings_updated(&mut server, parent).await;
            app.apply_permission_shortcut(
                &mut server,
                Some(backend),
                parent,
                full_access_selection(),
            )
            .await;
            let mut refused = String::new();
            while let Ok(event) = events.try_recv() {
                if let AppEvent::InsertHistoryCell(cell) = event {
                    refused.push_str(&lines_to_single_string(
                        &cell.transcript_lines(/*width*/ 80),
                    ));
                }
            }
            assert!(
                refused.contains(
                    "Wait for your /permissions choice to apply before using a permission shortcut."
                ),
                "{case}: {refused}"
            );
            assert_eq!(
                recorded_params(&requests, "thread/settings/update").len(),
                1,
                "{case}"
            );

            app.enqueue_thread_notification(
                parent,
                ServerNotification::ThreadSettingsUpdated(picker_settings),
            )
            .await?;
            app.apply_permission_shortcut(
                &mut server,
                Some(backend),
                parent,
                full_access_selection(),
            )
            .await;
            assert_eq!(
                recorded_params(&requests, "thread/settings/update").len(),
                2,
                "{case}"
            );
            if confirm_shortcut {
                let settings = next_thread_settings_updated(&mut server, parent).await;
                app.enqueue_thread_notification(
                    parent,
                    ServerNotification::ThreadSettingsUpdated(settings),
                )
                .await?;
                assert!(app.permission_selection_matches_widget(&full_access_selection()));
            }

            let mut tui = crate::tui::test_support::make_test_tui()?;
            let method = if fork {
                Box::pin(app.handle_event(
                    &mut tui,
                    &mut server,
                    AppEvent::ForkCurrentSession { name: None },
                ))
                .await?;
                "thread/fork"
            } else {
                app.start_fresh_session(
                    &mut tui,
                    &mut server,
                    FreshSessionStart::PreserveCurrentView(None),
                    /*initial_user_message*/ None,
                    /*new_thread_name*/ None,
                )
                .await;
                "thread/start"
            };
            let child = app.chat_widget.thread_id().expect("child thread");
            assert_ne!(child, parent, "{case}");
            let sent = recorded_params(&requests, method);
            let sent = sent.last().expect("child request");
            assert_eq!(
                serde_json::json!({
                    "permissions": sent["permissions"],
                    "approvalPolicy": sent["approvalPolicy"],
                    "approvalsReviewer": sent["approvalsReviewer"],
                }),
                serde_json::json!({
                    "permissions": ":read-only",
                    "approvalPolicy": "on-request",
                    "approvalsReviewer": "auto_review",
                }),
                "{case}"
            );
            let session = app.root_session().await.expect("child session");
            assert_eq!(
                (
                    session.active_permission_profile.map(|profile| profile.id),
                    session.approval_policy,
                    session.approvals_reviewer,
                ),
                (
                    Some(":read-only".to_string()),
                    AskForApproval::OnRequest,
                    ApprovalsReviewer::AutoReview,
                ),
                "{case}"
            );
            server.shutdown().await?;
            proxy.await??;
        }
    }
    Ok(())
}

/// A snapshot from before a picker choice can be delivered after the choice is accepted. What
/// children inherit comes from the accepted request alone, so that snapshot cannot change it, and
/// a later shortcut stays on its own thread.
#[tokio::test]
async fn children_inherit_the_accepted_picker_choice_despite_an_older_snapshot() -> Result<()> {
    let picker = PermissionProfileSelection {
        approval_policy: None,
        approvals_reviewer: Some(ApprovalsReviewer::AutoReview),
        ..read_only_selection()
    };
    for fork in [true, false] {
        let case = format!("fork={fork}");
        let (mut app, _events, _ops) = make_test_app_with_channels().await;
        app.config.ephemeral = false;
        app.config
            .permissions
            .approval_policy
            .set(AskForApproval::OnRequest.to_core())?;
        app.config
            .permissions
            .set_permission_profile_from_session_snapshot(PermissionProfileSnapshot::active(
                PermissionProfile::workspace_write(),
                ActivePermissionProfile::new(":workspace"),
            ))?;
        let (mut server, requests, proxy) =
            super::session_lifecycle_requests::start_recording_app_server(
                &app.config,
                /*blocked_thread_list*/ None,
                /*failed_thread_name*/ None,
            )
            .await?;
        let backend = server.backend_id();
        app.bind_test_backend(backend);
        let started = server.start_thread(&app.config).await?;
        let parent = started.session.thread_id;
        app.enqueue_primary_thread_session(started.session, started.turns)
            .await?;
        server.thread_inject_items(parent, vec![serde_json::from_value(serde_json::json!({
            "type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "saved history"}]
        }))?]).await?;

        // A snapshot of the settings before the choice, still undelivered when it is accepted.
        assert!(
            server
                .thread_settings_update(codex_app_server_protocol::ThreadSettingsUpdateParams {
                    thread_id: parent.to_string(),
                    effort: Some(codex_protocol::openai_models::ReasoningEffort::Low),
                    ..Default::default()
                })
                .await?
        );
        let older = next_thread_settings_updated(&mut server, parent).await;
        app.select_permission_profile(&mut server, picker.clone())
            .await;
        let picker_settings = next_thread_settings_updated(&mut server, parent).await;
        app.enqueue_thread_notification(parent, ServerNotification::ThreadSettingsUpdated(older))
            .await?;
        app.enqueue_thread_notification(
            parent,
            ServerNotification::ThreadSettingsUpdated(picker_settings),
        )
        .await?;
        app.apply_permission_shortcut(&mut server, Some(backend), parent, full_access_selection())
            .await;
        let settings = next_thread_settings_updated(&mut server, parent).await;
        app.enqueue_thread_notification(
            parent,
            ServerNotification::ThreadSettingsUpdated(settings),
        )
        .await?;
        assert!(
            app.permission_selection_matches_widget(&full_access_selection()),
            "{case}"
        );

        let mut tui = crate::tui::test_support::make_test_tui()?;
        let method = if fork {
            Box::pin(app.handle_event(
                &mut tui,
                &mut server,
                AppEvent::ForkCurrentSession { name: None },
            ))
            .await?;
            "thread/fork"
        } else {
            app.start_fresh_session(
                &mut tui,
                &mut server,
                FreshSessionStart::PreserveCurrentView(None),
                /*initial_user_message*/ None,
                /*new_thread_name*/ None,
            )
            .await;
            "thread/start"
        };
        assert_ne!(app.chat_widget.thread_id(), Some(parent), "{case}");
        let sent = recorded_params(&requests, method);
        let sent = sent.last().expect("child request");
        assert_eq!(
            serde_json::json!({
                "permissions": sent["permissions"],
                "approvalPolicy": sent["approvalPolicy"],
                "approvalsReviewer": sent["approvalsReviewer"],
            }),
            serde_json::json!({
                "permissions": ":read-only",
                "approvalPolicy": "on-request",
                "approvalsReviewer": "auto_review",
            }),
            "{case}"
        );
        server.shutdown().await?;
        proxy.await??;
    }
    Ok(())
}
