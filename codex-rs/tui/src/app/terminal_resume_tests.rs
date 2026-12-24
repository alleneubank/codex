#![cfg(test)]

use super::*;
#[cfg(unix)]
use crate::app::tests::test_thread_session;
#[cfg(unix)]
use futures::FutureExt;
#[cfg(unix)]
use pretty_assertions::assert_eq;

const TOKEN: &str = "test-pane-token-0123456789";

fn launch(token: String, path: &Path) -> Option<Launch> {
    let exe = AbsolutePathBuf::from_absolute_path_checked(path).unwrap();
    Launch::new(token, &exe, /*no_daemon*/ true)
}

#[test]
fn restore_requires_the_default_codex_home() -> std::io::Result<()> {
    let home = tempfile::tempdir()?;
    assert!(uses_default_home(&home.path().join(".codex"), home.path()));
    assert!(!uses_default_home(&home.path().join("other"), home.path()));
    Ok(())
}

#[cfg(unix)]
#[test]
fn rex_rejects_process_home_overrides_without_the_launch_contract() -> std::io::Result<()> {
    let user_home = tempfile::tempdir()?;
    let default_home = user_home.path().join(".codex");
    let auth_home = user_home.path().join("auth");
    let mut launch = launch(TOKEN.into(), Path::new("/opt/codex")).unwrap();
    launch.rex = true;
    assert!(launch.allows_default_home(&default_home, Some(user_home.path()), None, None));
    assert!(!launch.allows_default_home(
        &default_home,
        Some(user_home.path()),
        Some(default_home.as_os_str()),
        None,
    ));
    assert!(!launch.allows_default_home(
        &default_home,
        Some(user_home.path()),
        None,
        Some(auth_home.as_os_str()),
    ));
    Ok(())
}

#[cfg(unix)]
#[test]
fn unsupported_launch_settings_do_not_produce_a_yolo_record() {
    use clap::Parser as _;
    use codex_utils_cli::ApprovalModeCliArg;
    use codex_utils_cli::SandboxModeCliArg;

    let mut launch = launch(TOKEN.into(), Path::new("/opt/codex")).unwrap();
    launch.rex = true;
    let cli = crate::Cli::parse_from(["codex", "--yolo"]);
    let context = StartupContext {
        codex_home: Path::new("/opt/codex-home"),
        overrides: &[],
        explicit_remote: false,
        workload_identity: false,
        custom_loader: false,
        explicit_exec_server: false,
    };
    let command = |cli: &crate::Cli, launch: Launch, context: StartupContext<'_>| {
        let mut output = Vec::new();
        if let Some(launch) = cli.eligible_terminal_launch(launch, &context) {
            Reporter::new(launch).publish(
                Some((
                    ThreadId::new(),
                    &PathUri::from_host_native_path("/project").unwrap(),
                )),
                &mut output,
            );
        }
        output
    };
    assert!(!command(&cli, launch.clone(), context).is_empty());
    for unsupported in [
        StartupContext {
            explicit_remote: true,
            ..context
        },
        StartupContext {
            workload_identity: true,
            ..context
        },
        StartupContext {
            custom_loader: true,
            ..context
        },
        StartupContext {
            explicit_exec_server: true,
            ..context
        },
        StartupContext {
            overrides: &[(
                "model_providers.custom.env_key".into(),
                "SECRET_SENTINEL".into(),
            )],
            ..context
        },
    ] {
        assert!(command(&cli, launch.clone(), unsupported).is_empty());
    }
    for argument in [
        "--add-dir=/extra",
        "--oss",
        "--profile=custom",
        "--strict-config",
    ] {
        let cli = crate::Cli::parse_from(["codex", "--yolo", argument]);
        assert!(
            command(&cli, launch.clone(), context).is_empty(),
            "{argument}"
        );
    }
    let mut bypass = cli.clone();
    bypass.bypass_hook_trust = true;
    assert!(command(&bypass, launch.clone(), context).is_empty());
    let mut preset = cli.clone();
    preset.initial_approval_preset = Some(crate::cli::InitialApprovalPreset {
        config: Default::default(),
        overrides_root_permissions: true,
    });
    assert!(command(&preset, launch.clone(), context).is_empty());
    let mut sandbox = crate::Cli::parse_from(["codex"]);
    sandbox.sandbox_mode = Some(SandboxModeCliArg::DangerFullAccess);
    assert!(command(&sandbox, launch.clone(), context).is_empty());
    let mut approval = crate::Cli::parse_from(["codex"]);
    approval.approval_policy = Some(ApprovalModeCliArg::Never);
    assert!(command(&approval, launch.clone(), context).is_empty());

    let reported = |cli: &crate::Cli| {
        cli.eligible_terminal_launch(launch.clone(), &context)
            .and_then(|launch| launch.rex_options)
            .map(|options| options.args().map(str::to_owned).collect::<Vec<_>>())
    };
    let mut read_only = approval.clone();
    read_only.sandbox_mode = Some(SandboxModeCliArg::ReadOnly);
    assert_eq!(
        reported(&read_only),
        Some(
            ["--sandbox", "read-only", "--ask-for-approval", "never"]
                .map(String::from)
                .to_vec()
        )
    );
    for (sandbox_mode, approval_policy) in [
        (SandboxModeCliArg::WorkspaceWrite, ApprovalModeCliArg::Never),
        (SandboxModeCliArg::ReadOnly, ApprovalModeCliArg::OnRequest),
    ] {
        let mut looser = read_only.clone();
        looser.sandbox_mode = Some(sandbox_mode);
        looser.approval_policy = Some(approval_policy);
        assert_eq!(reported(&looser), None);
    }
    launch.rex = false;
    assert!(command(&cli, launch, context).is_empty());
}

#[cfg(not(unix))]
#[test]
fn resume_requires_platform_executable_checks() {
    assert!(launch(TOKEN.into(), &std::env::current_exe().unwrap()).is_none());
}

#[cfg(unix)]
#[test]
fn validates_the_native_path_and_redacts_the_token() {
    use std::os::unix::ffi::OsStrExt;
    let exe = Path::new("/opt/installed cli/codex");
    for value in ["short".into(), "a".repeat(65), format!("{TOKEN}:")] {
        assert!(launch(value, exe).is_none());
    }
    assert!(launch(TOKEN.into(), Path::new("/opt/invalid\npath")).is_none());
    let invalid = std::ffi::OsStr::from_bytes(b"/opt/\xff");
    assert!(launch(TOKEN.into(), Path::new(invalid)).is_none());
    let valid = launch(TOKEN.into(), exe).unwrap();
    assert!(!format!("{valid:?}").contains(TOKEN));
}

#[cfg(unix)]
fn confirmed_session(cwd: &Path) -> ThreadSessionState {
    let mut chat = test_thread_session(ThreadId::new(), cwd.to_owned());
    chat.runtime_workspace_roots
        .push(PathUri::from_host_native_path(cwd.join("optional")).unwrap());
    chat.confirmed_permissions = Some(Arc::new(crate::session_state::ConfirmedPermissions {
        scope: Some("test-scope".to_string()),
        block_directory_fork: false,
        profile: chat.permission_profile.clone(),
        active: chat.active_permission_profile.clone(),
        policy: chat.approval_policy,
        reviewer: chat.approvals_reviewer,
        cwd: chat.cwd.clone(),
        roots: chat.runtime_workspace_roots.clone(),
    }));
    chat
}

#[cfg(unix)]
#[tokio::test]
async fn saved_chat_switch_handoff_and_clear() -> std::io::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut chat = test_thread_session(ThreadId::new(), dir.path().to_owned());
    let path = dir.path().join("first");
    chat.rollout_path = Some(path.clone());
    std::fs::write(&path, "")?;
    let bin = tempfile::tempdir()?;
    let exe = bin.path().canonicalize()?.join("installed cli");
    let mut reporter = Reporter::new(launch(TOKEN.into(), &exe).unwrap());
    let mut output = Vec::new();
    let take = |buf: &mut Vec<u8>| String::from_utf8(std::mem::take(buf)).unwrap();
    reporter.update(Some(&chat), /*has_activity*/ false, &mut output);
    reporter.check_save().await.unwrap();
    reporter.update(Some(&chat), /*has_activity*/ true, &mut output);
    assert!(output.is_empty());
    std::fs::write(&path, "saved")?;
    reporter.check_save().await.unwrap();
    reporter.update(Some(&chat), /*has_activity*/ true, &mut output);
    let first = take(&mut output);
    let id = chat.thread_id.to_string();
    let argv = [exe.to_str().unwrap(), "resume", &id, "--no-daemon"]
        .map(|arg| STANDARD.encode(arg))
        .join(",");
    assert!(first.contains(&format!(":argv={argv}:cwd=")));
    reporter.update(Some(&chat), /*has_activity*/ false, &mut output);
    assert!(output.is_empty());
    let moved = dir.path().join("new project");
    std::fs::create_dir(&moved)?;
    chat.cwd = PathUri::from_host_native_path(&moved)?;
    reporter.update(Some(&chat), /*has_activity*/ false, &mut output);
    assert!(take(&mut output).contains(&STANDARD.encode(moved.to_str().unwrap())));

    // If the directory cannot be represented, the command still identifies the chat.
    let flag = STANDARD.encode("--no-daemon");
    for name in ["line\nbreak".to_owned(), "x".repeat(MAX_REPORT_BYTES)] {
        chat.cwd = PathUri::from_host_native_path(dir.path().join(name))?;
        reporter.publish(Some((chat.thread_id, &chat.cwd)), &mut output);
        assert!(output.len() <= MAX_REPORT_BYTES);
        assert!(take(&mut output).contains(&format!(",{flag}:mac=")));
    }

    // Clear the old record immediately, then publish the new one once saved.
    let mut next = test_thread_session(ThreadId::new(), dir.path().to_owned());
    let path = dir.path().join("second");
    next.rollout_path = Some(path.clone());
    reporter.update(Some(&next), /*has_activity*/ false, &mut output);
    assert!(take(&mut output).contains(":clear=1:"));
    std::fs::write(path, "saved")?;
    reporter.check_save().await.unwrap();
    reporter.update(Some(&next), /*has_activity*/ false, &mut &mut [][..]);
    reporter.update(Some(&next), /*has_activity*/ false, &mut output);
    let next_id = STANDARD.encode(next.thread_id.to_string());
    assert!(take(&mut output).contains(&next_id));
    reporter.invalidate();
    reporter.update(Some(&next), /*has_activity*/ false, &mut output);
    reporter.check_save().await.unwrap();
    reporter.update(Some(&next), /*has_activity*/ false, &mut output);
    assert!(take(&mut output).contains(&next_id));
    reporter.clear(&mut output);
    assert!(take(&mut output).contains(":clear=1:"));
    reporter.clear(&mut output);
    assert!(output.is_empty());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn background_side_grants_withdraw_and_recheck_the_parent_record() -> color_eyre::Result<()> {
    use crate::app::side::SideThreadState;
    use codex_protocol::permissions::NetworkSandboxPolicy;

    let project = tempfile::tempdir()?;
    let bin = tempfile::tempdir()?;
    let exe = bin.path().canonicalize()?.join("codex");
    let mut reporter = Reporter::new(launch(TOKEN.into(), &exe).unwrap());
    let mut app = crate::app::test_support::make_test_app().await;
    let mut parent = confirmed_session(project.path());
    let id = parent.thread_id;
    let rollout = project.path().join("saved");
    std::fs::write(&rollout, "saved")?;
    parent.rollout_path = Some(rollout);
    app.enqueue_primary_thread_session(parent, Vec::new())
        .await?;

    let mut side = confirmed_session(project.path());
    let child = side.thread_id;
    app.threads
        .side_threads
        .insert(child, SideThreadState::new(id));
    let store = app.ensure_thread_channel(child).store.clone();
    let read = PermissionProfile::read_only();
    let grant = PermissionProfile::workspace_write_with_path_uris(
        &[PathUri::from_host_native_path(bin.path())?],
        NetworkSandboxPolicy::Restricted,
        /*exclude_tmpdir_env_var*/ true,
        /*exclude_slash_tmp*/ true,
    );
    let parent_id = STANDARD.encode(id.to_string());
    // The parent stays ineligible from the first local edit until both profiles are safe.
    for (local, server, action) in [
        (&read, &read, parent_id.as_str()),
        (&grant, &read, ":clear=1:"),
        (&grant, &grant, ""),
        (&read, &grant, ""),
        (&read, &read, parent_id.as_str()),
    ] {
        side.permission_profile.clone_from(local);
        Arc::make_mut(side.confirmed_permissions.as_mut().unwrap())
            .profile
            .clone_from(server);
        store.lock().await.session = Some(side.clone());
        let mut output = Vec::new();
        if local == &read && server == &read {
            for thread in [id, child] {
                let channel = app.ensure_thread_channel(thread).store.clone();
                channel.lock().await.set_active_turn_id("running".into());
                reporter.update_from_app(&app, &mut output).await;
                assert_eq!(reporter.check_save().await, None);
                channel.lock().await.clear_active_turn_id();
            }
        }
        reporter.update_from_app(&app, &mut output).await;
        reporter.check_save().await.unwrap();
        reporter.update_from_app(&app, &mut output).await;
        let frame = std::str::from_utf8(&output)?;
        if action.is_empty() {
            assert!(frame.is_empty());
        } else {
            assert_eq!(frame.matches("\x1b]7577;").count(), 1);
            assert!(frame.contains(action));
        }
    }
    assert_eq!(app.current_displayed_thread_id(), Some(id));
    let mut output = Vec::new();
    let mut update = Box::pin(reporter.update_from_app(&app, &mut output));
    {
        let _busy = app.root_channel().unwrap().store.try_lock().unwrap();
        assert!(update.as_mut().now_or_never().is_none());
    }
    update.await;
    assert!(output.is_empty());

    app.ensure_thread_channel(child).mark_replay_only();
    reporter.update_from_app(&app, &mut output).await;
    assert!(std::str::from_utf8(&output)?.contains(":clear=1:"));
    assert_eq!(reporter.check_save().await, None);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn yolo_reports_only_while_the_primary_grant_matches_the_launch() -> color_eyre::Result<()> {
    use crate::app::side::SideThreadState;

    let project = tempfile::tempdir()?;
    let bin = tempfile::tempdir()?;
    let mut launch = launch(TOKEN.into(), &bin.path().canonicalize()?.join("codex")).unwrap();
    launch.rex_options = RexOptions::new(
        /*yolo*/ true,
        /*read_only*/ false,
        /*search*/ false,
        None,
        &[],
    );
    let mut reporter = Reporter::new(launch.clone());
    let mut app = crate::app::test_support::make_test_app().await;
    let mut parent = confirmed_session(project.path());
    parent.permission_profile = PermissionProfile::Disabled;
    parent.approval_policy = AskForApproval::Never;
    let confirmed = Arc::make_mut(parent.confirmed_permissions.as_mut().unwrap());
    confirmed.profile = PermissionProfile::Disabled;
    confirmed.policy = AskForApproval::Never;
    let rollout = project.path().join("saved");
    std::fs::write(&rollout, "saved")?;
    parent.rollout_path = Some(rollout);
    let id = parent.thread_id;
    app.enqueue_primary_thread_session(parent.clone(), Vec::new())
        .await?;

    let root = app.root_channel().unwrap().store.clone();
    let mut output = Vec::new();
    reporter.update_from_app(&app, &mut output).await;
    reporter.check_save().await;
    reporter.update_from_app(&app, &mut output).await;
    let flag = STANDARD.encode(YOLO_FLAG);
    assert!(std::str::from_utf8(&output)?.contains(&flag));

    let mut downgraded = parent.clone();
    downgraded.permission_profile = PermissionProfile::read_only();
    root.lock().await.session = Some(downgraded.clone());
    output.clear();
    reporter.update_from_app(&app, &mut output).await;
    assert!(std::str::from_utf8(&output)?.contains(":clear=1:"));
    Arc::make_mut(downgraded.confirmed_permissions.as_mut().unwrap()).profile =
        PermissionProfile::read_only();
    root.lock().await.session = Some(downgraded);
    output.clear();
    reporter.update_from_app(&app, &mut output).await;
    assert!(output.is_empty());

    root.lock().await.session = Some(parent.clone());
    reporter.update_from_app(&app, &mut output).await;
    reporter.check_save().await;
    reporter.update_from_app(&app, &mut output).await;
    assert!(std::str::from_utf8(&output)?.contains(&flag));

    let mut child = parent.clone();
    child.thread_id = ThreadId::new();
    let child_id = child.thread_id;
    app.threads
        .side_threads
        .insert(child_id, SideThreadState::new(id));
    app.ensure_thread_channel(child_id)
        .store
        .lock()
        .await
        .session = Some(child);
    output.clear();
    reporter.update_from_app(&app, &mut output).await;
    assert!(std::str::from_utf8(&output)?.contains(":clear=1:"));
    output.clear();
    reporter.check_save().await;
    reporter.update_from_app(&app, &mut output).await;
    assert!(output.is_empty());

    let write = WriteAccess::for_session(&parent).unwrap();
    assert!(
        write
            .allows_installation(launch.executable.as_path(), /*explicit_yolo*/ false)
            .is_none()
    );
    assert!(
        write
            .allows_installation(
                &project.path().canonicalize()?.join("codex"),
                /*explicit_yolo*/ true
            )
            .is_none()
    );
    Ok(())
}
