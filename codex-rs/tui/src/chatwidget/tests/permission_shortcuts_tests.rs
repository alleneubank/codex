use super::permissions::requirements_stack;
use super::*;
use ApprovalsReviewer::AutoReview;
use ApprovalsReviewer::User;
use codex_protocol::models::BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS;
use pretty_assertions::assert_eq;

#[tokio::test]
async fn permission_shortcuts_reject_ambiguous_control_bindings() {
    for (action, confirmation_required) in [
        ("next_permission_mode", false),
        ("previous_permission_mode", true),
    ] {
        let (mut chat, mut events, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
        chat.thread_id = Some(ThreadId::new());
        chat.set_feature_enabled(Feature::GuardianApproval, /*enabled*/ true);
        #[cfg(target_os = "windows")]
        chat.set_windows_sandbox_mode(Some(WindowsSandboxSetupMode::Unelevated));
        chat.config
            .permissions
            .set_permission_profile_from_session_snapshot(PermissionProfileSnapshot::active(
                PermissionProfile::read_only(),
                ActivePermissionProfile::new(":read-only"),
            ))
            .expect("set initial read-only mode");
        chat.config.approvals_reviewer = User;
        chat.permission_discovery = Some(crate::permission_discovery::PermissionDiscovery::local(
            &chat.config,
        ));
        let ambiguous = toml::from_str(&format!("[chat]\n{action} = 'ctrl-с'")).unwrap();
        assert!(crate::keymap::RuntimeKeymap::from_config(&ambiguous).is_err());
        let config = toml::from_str(&format!("[chat]\n{action} = 'alt-y'")).unwrap();
        let runtime = crate::keymap::RuntimeKeymap::from_config(&config).unwrap();
        chat.apply_keymap_update(config, &runtime);
        while events.try_recv().is_ok() {}

        for base_layout in [Some(('c', KeyModifiers::CONTROL)), None] {
            chat.handle_key_event(KeyEvent {
                base_layout,
                ..KeyEvent::new(KeyCode::Char('с'), KeyModifiers::CONTROL)
            });
            assert!(
                !std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(
                    event,
                    AppEvent::ApplyPermissionShortcut { .. }
                        | AppEvent::OpenFullAccessConfirmation { .. }
                )),
                "physical cancellation must not select or open a permission confirmation"
            );
        }
        chat.handle_key_event(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::ALT));
        assert!(
            std::iter::from_fn(|| events.try_recv().ok()).any(|event| match event {
                AppEvent::ApplyPermissionShortcut { selection, .. } => {
                    !confirmation_required && selection.profile_id == ":workspace"
                }
                AppEvent::OpenFullAccessConfirmation {
                    context: FullAccessConfirmationContext::PermissionShortcut { selection, .. },
                    ..
                } => {
                    confirmation_required
                        && selection.profile_id == BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS
                }
                _ => false,
            }),
            "the safe shortcut must preserve the selected mode's confirmation policy: {action}"
        );
    }
}

fn configure_permission_shortcuts(
    chat: &mut ChatWidget,
    thread_id: ThreadId,
    guardian_approval_enabled: bool,
) {
    chat.thread_id = Some(thread_id);
    chat.set_feature_enabled(Feature::GuardianApproval, guardian_approval_enabled);
    chat.chat_keymap.next_permission_mode = vec![crate::key_hint::plain(KeyCode::F(8))];
    chat.chat_keymap.previous_permission_mode = vec![crate::key_hint::plain(KeyCode::F(7))];
    #[cfg(target_os = "windows")]
    {
        chat.set_windows_sandbox_mode(Some(WindowsSandboxSetupMode::Unelevated));
    }
    chat.permission_discovery = Some(crate::permission_discovery::PermissionDiscovery::local(
        &chat.config,
    ));
}

fn set_current_permission_mode(
    chat: &mut ChatWidget,
    profile: PermissionProfile,
    profile_id: &str,
    approval: AskForApproval,
    reviewer: ApprovalsReviewer,
) {
    chat.config
        .permissions
        .set_permission_profile_from_session_snapshot(PermissionProfileSnapshot::active(
            profile,
            ActivePermissionProfile::new(profile_id),
        ))
        .expect("set current profile");
    chat.config
        .permissions
        .approval_policy
        .set(approval.to_core())
        .expect("set current approval policy");
    chat.config.approvals_reviewer = reviewer;
}

fn expect_full_access_confirmation(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<AppEvent>,
    expected_thread_id: ThreadId,
) -> (ApprovalPreset, FullAccessConfirmationContext) {
    let AppEvent::OpenFullAccessConfirmation { preset, context } =
        rx.try_recv().expect("full-access confirmation")
    else {
        panic!("full access must be confirmed before the shortcut applies it");
    };
    let FullAccessConfirmationContext::PermissionShortcut {
        thread_id,
        selection,
        ..
    } = &context
    else {
        panic!("full access must retain the shortcut continuation");
    };
    assert_eq!(
        (
            preset.id,
            *thread_id,
            selection.profile_id.as_str(),
            selection.approval_policy,
            selection.approvals_reviewer,
            selection.display_label.as_str(),
        ),
        (
            "full-access",
            expected_thread_id,
            BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS,
            Some(AskForApproval::Never),
            Some(User),
            "Full Access",
        )
    );
    (preset, context)
}

#[tokio::test]
async fn permission_shortcuts_cycle_builtin_modes() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let thread_id = ThreadId::new();
    configure_permission_shortcuts(
        &mut chat, thread_id, /*guardian_approval_enabled*/ true,
    );
    chat.config.config_layer_stack = requirements_stack(
        serde_json::from_value(serde_json::json!({
            "allowed_approvals_reviewers": ["auto_review"],
            "allowed_permission_profiles": {":workspace": false, ":read-only": false}
        }))
        .unwrap(),
    );
    chat.turn_lifecycle.agent_turn_running = true;
    for (current, reviewer, key, expected, next_reviewer) in [
        (":workspace", User, KeyCode::F(8), ":workspace", AutoReview),
        (
            BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS,
            User,
            KeyCode::F(8),
            ":read-only",
            User,
        ),
        (":read-only", User, KeyCode::F(8), ":workspace", User),
        (
            BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS,
            User,
            KeyCode::F(7),
            ":workspace",
            AutoReview,
        ),
    ] {
        let (profile, approval) = match current {
            ":read-only" => (PermissionProfile::read_only(), AskForApproval::OnRequest),
            BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS => {
                (PermissionProfile::Disabled, AskForApproval::Never)
            }
            _ => (
                PermissionProfile::workspace_write(),
                AskForApproval::OnRequest,
            ),
        };
        set_current_permission_mode(&mut chat, profile, current, approval, reviewer);
        chat.handle_key_event(KeyEvent::from(key));
        chat.handle_key_event(KeyEvent::from(key));
        let AppEvent::ApplyPermissionShortcut {
            thread_id: target,
            selection,
            ..
        } = rx.try_recv().expect("permission selection")
        else {
            panic!("expected one typed permission selection");
        };
        assert_eq!(
            (
                target,
                selection.profile_id.as_str(),
                selection.approval_policy,
                selection.approvals_reviewer
            ),
            (
                thread_id,
                expected,
                Some(AskForApproval::OnRequest),
                Some(next_reviewer)
            )
        );
        assert!(
            rx.try_recv().is_err(),
            "pending shortcut must not be duplicated"
        );
        chat.complete_permission_shortcut(thread_id);
    }
    #[cfg(target_os = "windows")]
    {
        chat.set_windows_sandbox_mode(/*mode*/ None);
        chat.config
            .permissions
            .set_permission_profile(PermissionProfile::read_only())
            .unwrap();
        chat.config.approvals_reviewer = User;
        chat.handle_key_event(KeyEvent::from(KeyCode::F(8)));
        assert!(matches!(
            rx.try_recv(),
            Ok(AppEvent::ApplyPermissionShortcut {
                selection: PermissionProfileSelection {
                    approvals_reviewer: Some(AutoReview),
                    ..
                },
                ..
            })
        ));
        assert!(rx.try_recv().is_err());
        chat.complete_permission_shortcut(thread_id);
        chat.windows_sandbox_host = crate::app::WindowsSandboxHost::Remote;
        chat.handle_key_event(KeyEvent::from(KeyCode::F(8)));
        assert!(matches!(
            rx.try_recv(),
            Ok(AppEvent::ApplyPermissionShortcut {
                selection: PermissionProfileSelection {
                    profile_id,
                    approvals_reviewer: Some(User),
                    ..
                },
                ..
            }) if profile_id == ":workspace"
        ));
    }
}

#[tokio::test]
async fn permission_shortcuts_route_full_access_through_confirmation() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let thread_id = ThreadId::new();
    configure_permission_shortcuts(
        &mut chat, thread_id, /*guardian_approval_enabled*/ false,
    );
    for (current, profile, key) in [
        (
            ":workspace",
            PermissionProfile::workspace_write(),
            KeyCode::F(8),
        ),
        (":read-only", PermissionProfile::read_only(), KeyCode::F(7)),
    ] {
        set_current_permission_mode(&mut chat, profile, current, AskForApproval::OnRequest, User);

        chat.handle_key_event(KeyEvent::from(key));

        let _confirmation = expect_full_access_confirmation(&mut rx, thread_id);
        assert!(rx.try_recv().is_err(), "must emit only the confirmation");
        chat.complete_permission_shortcut(thread_id);
    }
}

#[tokio::test]
async fn permission_shortcut_full_access_confirmation_controls_session_action() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let thread_id = ThreadId::new();
    configure_permission_shortcuts(
        &mut chat, thread_id, /*guardian_approval_enabled*/ false,
    );
    set_current_permission_mode(
        &mut chat,
        PermissionProfile::workspace_write(),
        ":workspace",
        AskForApproval::OnRequest,
        User,
    );

    chat.handle_key_event(KeyEvent::from(KeyCode::F(8)));
    chat.handle_key_event(KeyEvent::from(KeyCode::F(8)));
    let (preset, context) = expect_full_access_confirmation(&mut rx, thread_id);
    assert!(
        rx.try_recv().is_err(),
        "pending confirmation must not repeat"
    );
    chat.open_full_access_confirmation(preset, context);
    chat.handle_key_event(KeyEvent::from(KeyCode::Down));
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    assert!(rx.try_recv().is_err(), "cancel must not apply permissions");
    assert_eq!(
        (
            chat.config
                .permissions
                .active_permission_profile()
                .map(|profile| profile.id),
            chat.config.permissions.permission_profile().clone(),
            AskForApproval::from(chat.config.permissions.approval_policy.value()),
        ),
        (
            Some(":workspace".to_string()),
            PermissionProfile::workspace_write(),
            AskForApproval::OnRequest,
        )
    );

    chat.handle_key_event(KeyEvent::from(KeyCode::F(8)));
    let (preset, context) = expect_full_access_confirmation(&mut rx, thread_id);
    chat.open_full_access_confirmation(preset, context);
    chat.handle_key_event(KeyEvent::from(KeyCode::Enter));

    let AppEvent::ApplyPermissionShortcut {
        thread_id: source_thread_id,
        selection,
        ..
    } = rx.try_recv().expect("confirmed full-access shortcut")
    else {
        panic!("confirmation must apply through the session shortcut path");
    };
    assert_eq!(
        (
            source_thread_id,
            selection.profile_id,
            selection.approval_policy,
            selection.approvals_reviewer,
            selection.display_label,
        ),
        (
            thread_id,
            BUILT_IN_PERMISSION_PROFILE_DANGER_FULL_ACCESS.to_string(),
            Some(AskForApproval::Never),
            Some(User),
            "Full Access".to_string(),
        )
    );
    assert!(rx.try_recv().is_err(), "must emit only one session action");
}

#[tokio::test]
async fn permission_shortcuts_skip_disallowed_full_access() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    let thread_id = ThreadId::new();
    configure_permission_shortcuts(
        &mut chat, thread_id, /*guardian_approval_enabled*/ false,
    );
    chat.permission_discovery
        .as_mut()
        .expect("permission catalog")
        .requirements = Some(
        serde_json::from_value(serde_json::json!({
            "allowedPermissionProfiles": {
                ":workspace": true,
                ":read-only": true,
                ":danger-full-access": false
            }
        }))
        .expect("server requirements"),
    );
    set_current_permission_mode(
        &mut chat,
        PermissionProfile::workspace_write(),
        ":workspace",
        AskForApproval::OnRequest,
        User,
    );

    chat.handle_key_event(KeyEvent::from(KeyCode::F(8)));

    let AppEvent::ApplyPermissionShortcut {
        thread_id: source_thread_id,
        selection,
        ..
    } = rx.try_recv().expect("next allowed permission selection")
    else {
        panic!("disallowed full access must be skipped");
    };
    assert_eq!(
        (source_thread_id, selection.profile_id),
        (thread_id, ":read-only".to_string())
    );
    assert!(rx.try_recv().is_err(), "must emit only one selection");
}

#[tokio::test]
async fn permission_shortcuts_respect_managed_mode_requirements() {
    let (mut chat, mut rx, _op_rx) = make_chatwidget_manual(/*model_override*/ None).await;
    chat.thread_id = Some(ThreadId::new());
    chat.set_feature_enabled(Feature::GuardianApproval, /*enabled*/ true);
    chat.config.approvals_reviewer = AutoReview;
    chat.chat_keymap.next_permission_mode = vec![crate::key_hint::plain(KeyCode::F(8))];
    chat.config
        .permissions
        .set_permission_profile_from_session_snapshot(PermissionProfileSnapshot::active(
            PermissionProfile::workspace_write(),
            ActivePermissionProfile::new(":workspace"),
        ))
        .expect("set active profile");

    for requirements in [
        serde_json::json!({"allowedApprovalsReviewers": ["auto_review"]}),
        serde_json::json!({"autoReview": {"requiredOnModels": [chat.current_model()]}}),
        serde_json::json!({"allowedPermissionProfiles": {":workspace": false, ":read-only": false, ":danger-full-access": false}}),
    ] {
        let mut discovery = crate::permission_discovery::PermissionDiscovery::local(&chat.config);
        discovery.requirements = Some(serde_json::from_value(requirements).unwrap());
        chat.permission_discovery = Some(discovery);
        chat.handle_key_event(KeyEvent::from(KeyCode::F(8)));
        let AppEvent::InsertHistoryCell(cell) = rx.try_recv().expect("unavailable-mode notice")
        else {
            panic!("must not submit a forbidden mode");
        };
        insta::assert_snapshot!(
            "permission_shortcut_no_alternative",
            lines_to_single_string(&cell.display_lines(/*width*/ 80))
        );
        assert!(rx.try_recv().is_err(), "must not submit a forbidden mode");
    }
}

#[tokio::test]
async fn permission_shortcuts_load_once_and_reuse_the_picker_catalog() {
    let (mut chat, mut events, _ops) = make_chatwidget_manual(/*model_override*/ None).await;
    let thread_id = ThreadId::new();
    chat.thread_id = Some(thread_id);
    chat.chat_keymap.next_permission_mode = vec![crate::key_hint::plain(KeyCode::F(8))];
    chat.handle_key_event(KeyEvent::from(KeyCode::F(8)));
    let request_id = assert_matches!(events.try_recv(), Ok(AppEvent::FetchPermissionProfiles { request_id, .. }) => request_id);
    assert!(chat.bottom_pane.has_active_view());
    chat.handle_key_event(KeyEvent::from(KeyCode::Esc));
    chat.handle_key_event(KeyEvent::from(KeyCode::F(8)));
    assert!(events.try_recv().is_err(), "reuse pending fetch");
    chat.on_permission_profiles_loaded(
        request_id,
        Ok(crate::permission_discovery::PermissionDiscovery::local(
            &chat.config,
        )),
    );
    chat.handle_key_event(KeyEvent::from(KeyCode::Esc));
    chat.open_permissions_popup();
    assert!(chat.bottom_pane.has_active_view());
    assert!(
        events.try_recv().is_err(),
        "reopening must use the cached catalog"
    );
    chat.handle_key_event(KeyEvent::from(KeyCode::Esc));
    chat.handle_key_event(KeyEvent::from(KeyCode::F(8)));
    assert_matches!(
        events.try_recv(),
        Ok(AppEvent::ApplyPermissionShortcut { .. })
    );
    chat.complete_permission_shortcut(thread_id);
    chat.pause_for_disconnect();
    while events.try_recv().is_ok() {}
    chat.handle_key_event(KeyEvent::from(KeyCode::F(8)));
    assert_matches!(
        events.try_recv(),
        Ok(AppEvent::FetchPermissionProfiles { .. })
    );
}
