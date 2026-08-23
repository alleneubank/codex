use super::*;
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
    app.app_server_backend_id = Some(backend);
    let started = app_server.start_thread(&app.config).await?;
    let thread_id = started.session.thread_id;
    app.chat_widget
        .handle_thread_session_quiet(started.session.clone());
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
    let resume_permissions = app.resume_permission_overrides(&app.config);
    assert!(!resume_permissions.profile);
    assert!(!resume_permissions.approval_policy);
    assert!(!resume_permissions.approvals_reviewer);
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
        app.app_server_backend_id = Some(backend);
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
    app.app_server_backend_id = Some(backend);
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
    let resume = app.resume_permission_overrides(&app.config);
    assert!(resume.profile && resume.approval_policy && resume.approvals_reviewer);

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
