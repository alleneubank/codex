#![allow(clippy::expect_used)]

use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use codex_config::ConfigLayerEntry;
use codex_config::ConfigLayerSource;
use codex_config::ConfigLayerStack;
use codex_config::ConfigRequirements;
use codex_config::ConfigRequirementsToml;
use codex_config::HookEventsToml;
use codex_config::HookHandlerConfig;
use codex_config::HookStateToml;
use codex_config::MatcherGroup;
use codex_config::TomlValue;
use codex_hooks::HookMcpCall;
use codex_hooks::HookMcpExecutor;
use codex_hooks::HookMcpOutput;
use codex_hooks::Hooks;
use codex_hooks::HooksConfig;
use codex_hooks::PreToolUseRequest;
use codex_hooks::StopHookTarget;
use codex_hooks::StopRequest;
use codex_hooks::list_hooks;
use codex_plugin::PluginHookSource;
use codex_plugin::PluginId;
use codex_protocol::ThreadId;
use codex_protocol::protocol::HookRunStatus;
use codex_utils_absolute_path::AbsolutePathBuf;
use futures::FutureExt;
use futures::future::BoxFuture;
use pretty_assertions::assert_eq;
use sha2::Digest;
use sha2::Sha256;
use tempfile::TempDir;

struct NoopMcpExecutor;

impl HookMcpExecutor for NoopMcpExecutor {
    fn execute(&self, _call: HookMcpCall) -> BoxFuture<'_, anyhow::Result<HookMcpOutput>> {
        async move {
            Ok(HookMcpOutput {
                result: codex_protocol::mcp::CallToolResult {
                    content: Vec::new(),
                    structured_content: None,
                    is_error: Some(false),
                    meta: None,
                },
                source_tool_namespace: None,
            })
        }
        .boxed()
    }
}

fn abs(path: impl AsRef<Path>) -> AbsolutePathBuf {
    AbsolutePathBuf::try_from(path.as_ref().to_path_buf()).expect("absolute path")
}

fn write_plugin_version(
    root: &Path,
    plugin_id: &str,
    marker_file: &Path,
    version_tag: &str,
    extra_events: impl FnOnce(&mut HookEventsToml),
) -> PluginHookSource {
    fs::create_dir_all(root.join("hooks")).expect("create hooks dir");
    let pre_script = root.join("hooks/pre_tool.py");
    fs::write(
        &pre_script,
        format!(
            r#"import json, sys
from pathlib import Path

payload = json.load(sys.stdin)
Path(r"{marker}").write_text("{tag}:pre\n", encoding="utf-8")
cmd = payload.get("tool_input", {{}}).get("command", "")
if "--no-verify" in cmd:
    print(json.dumps({{"decision": "block", "reason": "blocked by {tag}"}}))
"#,
            marker = marker_file.display(),
            tag = version_tag,
        ),
    )
    .expect("write pre_tool.py");
    let stop_script = root.join("hooks/stop.py");
    fs::write(
        &stop_script,
        format!(
            r#"from pathlib import Path
with Path(r"{marker}").open("a", encoding="utf-8") as handle:
    handle.write("{tag}:stop\n")
"#,
            marker = marker_file.display(),
            tag = version_tag,
        ),
    )
    .expect("write stop.py");

    let mut hooks = HookEventsToml {
        pre_tool_use: vec![MatcherGroup {
            matcher: Some("^Bash$".to_string()),
            hooks: vec![HookHandlerConfig::Command {
                command: format!("python3 {}", pre_script.display()),
                command_windows: None,
                timeout_sec: Some(10),
                r#async: false,
                status_message: None,
                on_failure: None,
                include_workspace_roots: false,
                additional_context_limit: None,
            }],
        }],
        stop: vec![MatcherGroup {
            matcher: None,
            hooks: vec![HookHandlerConfig::Command {
                command: format!("python3 {}", stop_script.display()),
                command_windows: None,
                timeout_sec: Some(10),
                r#async: false,
                status_message: None,
                on_failure: None,
                include_workspace_roots: false,
                additional_context_limit: None,
            }],
        }],
        ..Default::default()
    };
    extra_events(&mut hooks);

    let plugin_root = abs(root);
    PluginHookSource {
        plugin_id: PluginId::parse(plugin_id).expect("plugin id"),
        plugin_root: plugin_root.clone(),
        plugin_data_root: plugin_root.join("data"),
        source_path: plugin_root.join("hooks/hooks.json"),
        source_relative_path: "hooks/hooks.json".to_string(),
        hooks,
    }
}

fn config_stack_for_states(
    config_path: AbsolutePathBuf,
    states: &HashMap<String, HookStateToml>,
) -> ConfigLayerStack {
    fs::write(config_path.as_path(), render_hook_state_toml(states)).expect("write config.toml");
    let state_json: serde_json::Map<String, serde_json::Value> = states
        .iter()
        .map(|(key, state)| {
            (
                key.clone(),
                serde_json::to_value(state).expect("serialize hook state"),
            )
        })
        .collect();
    let config: TomlValue = serde_json::from_value(serde_json::json!({
        "hooks": {
            "state": state_json,
        },
    }))
    .expect("config TOML should deserialize");
    ConfigLayerStack::new(
        vec![ConfigLayerEntry::new(
            ConfigLayerSource::User {
                file: config_path,
                profile: None,
            },
            config,
        )],
        ConfigRequirements::default(),
        ConfigRequirementsToml::default(),
    )
    .expect("config layer stack")
}

fn approval_entries_for_sources(sources: &[PluginHookSource]) -> Vec<(String, String, String)> {
    let outcome = list_hooks(HooksConfig {
        feature_enabled: true,
        plugin_hook_sources: sources.to_vec(),
        ..Default::default()
    });
    outcome
        .hooks
        .into_iter()
        .filter(|entry| !entry.builtin)
        .map(|entry| {
            let (decl, content) = entry
                .current_hash
                .split_once('/')
                .expect("plugin hash includes declaration and content");
            (entry.key, decl.to_string(), content.to_string())
        })
        .collect()
}

fn render_hook_state_toml(states: &HashMap<String, HookStateToml>) -> String {
    let mut out = String::new();
    let mut keys: Vec<&String> = states.keys().collect();
    keys.sort();
    for key in keys {
        let state = &states[key];
        let escaped_key = serde_json::to_string(key).expect("escape key");
        out.push_str(&format!("[hooks.state.{escaped_key}]\n"));
        if let Some(enabled) = state.enabled {
            out.push_str(&format!("enabled = {enabled}\n"));
        }
        if let Some(trusted_hash) = &state.trusted_hash {
            let val = serde_json::to_string(trusted_hash).expect("escape hash");
            out.push_str(&format!("trusted_hash = {val}\n"));
        }
        if let Some(trusted_content_hash) = &state.trusted_content_hash {
            let val = serde_json::to_string(trusted_content_hash).expect("escape content hash");
            out.push_str(&format!("trusted_content_hash = {val}\n"));
        }
        out.push('\n');
    }
    out
}

fn modern_states_for_sources(sources: &[PluginHookSource]) -> HashMap<String, HookStateToml> {
    approval_entries_for_sources(sources)
        .into_iter()
        .map(|(key, decl, content)| {
            (
                key,
                HookStateToml {
                    enabled: None,
                    trusted_hash: Some(decl),
                    trusted_content_hash: Some(content),
                },
            )
        })
        .collect()
}

fn hooks_config(
    stack: ConfigLayerStack,
    sources: Vec<PluginHookSource>,
    feature_enabled: bool,
) -> HooksConfig {
    HooksConfig {
        feature_enabled,
        config_layer_stack: Some(stack),
        plugin_hook_sources: sources,
        ..Default::default()
    }
}

fn pre_tool_request(cwd: &Path, command: &str) -> PreToolUseRequest {
    PreToolUseRequest {
        session_id: ThreadId::new(),
        turn_id: "turn-1".to_string(),
        subagent: None,
        cwd: abs(cwd),
        tool_cwd: None,
        transcript_path: None,
        model: "gpt-test".to_string(),
        permission_mode: "default".to_string(),
        tool_name: "Bash".to_string(),
        matcher_aliases: Vec::new(),
        tool_use_id: "tool-1".to_string(),
        parent_tool_use_id: None,
        tool_target_is_remote: None,
        tool_input: serde_json::json!({ "command": command }),
        review_only: false,
    }
}

fn stop_request(cwd: &Path) -> StopRequest {
    StopRequest {
        session_id: ThreadId::new(),
        turn_id: "turn-1".to_string(),
        cwd: abs(cwd),
        transcript_path: None,
        model: "gpt-test".to_string(),
        permission_mode: "default".to_string(),
        request_metadata: None,
        stop_hook_active: false,
        last_assistant_message: Some("done".to_string()),
        target: StopHookTarget::Stop,
    }
}

fn legacy_trust_file(config_path: &Path, plugin_id: &str) -> std::path::PathBuf {
    let mut identity = Sha256::new();
    for part in [
        config_path.as_os_str().as_encoded_bytes(),
        plugin_id.as_bytes(),
    ] {
        identity.update((part.len() as u64).to_le_bytes());
        identity.update(part);
    }
    config_path
        .parent()
        .expect("config parent")
        .join(".hook-trust")
        .join(format!("{:x}", identity.finalize()))
}

#[tokio::test]
async fn stale_root_re_resolves_trusted_upgrade_and_preserves_exec_time_verify() {
    let temp = TempDir::new().expect("tempdir");
    let config_path = abs(temp.path().join("config.toml"));
    let marker = temp.path().join("hook.log");
    let v1_root = temp.path().join("plugins/28.1.0");
    let v2_root = temp.path().join("plugins/28.2.0");

    let v1 = write_plugin_version(&v1_root, "agent-workflows@send", &marker, "v1", |_| {});
    let v1_states = modern_states_for_sources(std::slice::from_ref(&v1));
    let stack = config_stack_for_states(config_path.clone(), &v1_states);
    let (hooks, _rx) = Hooks::new(
        hooks_config(stack.clone(), vec![v1], /*feature_enabled*/ true),
        ThreadId::new(),
        Arc::new(NoopMcpExecutor),
    )
    .expect("create hooks");

    // Acceptance (c): intact root is not stale.
    assert!(hooks.stale_plugin_ids().is_empty());

    // Upgrade on disk: remove v1, install v2, approve v2 in config.toml.
    fs::remove_dir_all(&v1_root).expect("remove v1");
    let v2 = write_plugin_version(&v2_root, "agent-workflows@send", &marker, "v2", |_| {});
    let v2_states = modern_states_for_sources(std::slice::from_ref(&v2));
    fs::write(config_path.as_path(), render_hook_state_toml(&v2_states)).expect("approve v2");

    let stale = hooks.stale_plugin_ids();
    assert_eq!(stale, HashSet::from(["agent-workflows@send".to_string()]));

    let candidate_config = hooks_config(stack, vec![v2], /*feature_enabled*/ true);
    let resolved = hooks
        .resolve_stale_plugin_hooks(&stale, &candidate_config, Some(v2_states), &HashSet::new())
        .await
        .expect("trusted v2 should resolve");
    assert!(resolved.stale_plugin_ids().is_empty());

    // Acceptance (a): PreToolUse blocks --no-verify and Stop runs from v2.
    let pre = resolved
        .run_pre_tool_use(pre_tool_request(temp.path(), "git commit --no-verify"))
        .await;
    assert!(pre.should_block);
    assert_eq!(pre.block_reason.as_deref(), Some("blocked by v2"));
    let stop = resolved.run_stop(stop_request(temp.path())).await;
    assert_eq!(stop.hook_events[0].run.status, HookRunStatus::Completed);
    assert_eq!(
        fs::read_to_string(&marker).expect("read marker"),
        "v2:pre\nv2:stop\n"
    );

    // Execution-time TOCTOU: tampering v2 after resolution fails verify() and runs nothing.
    fs::remove_file(&marker).expect("clear marker");
    fs::write(v2_root.join("hooks/pre_tool.py"), "raise SystemExit(0)\n").expect("tamper v2");
    let tampered = resolved
        .run_pre_tool_use(pre_tool_request(temp.path(), "echo ok"))
        .await;
    assert_eq!(tampered.hook_events[0].run.status, HookRunStatus::Failed);
    assert!(!marker.exists());
}

#[tokio::test]
async fn stale_root_rejects_untrusted_upgrade_and_self_heals_once_approved() {
    let temp = TempDir::new().expect("tempdir");
    let config_path = abs(temp.path().join("config.toml"));
    let marker = temp.path().join("hook.log");
    let v1_root = temp.path().join("plugins/28.1.0");
    let v2_root = temp.path().join("plugins/28.2.0");

    let v1 = write_plugin_version(&v1_root, "agent-workflows@send", &marker, "v1", |_| {});
    let v1_states = modern_states_for_sources(std::slice::from_ref(&v1));
    let stack = config_stack_for_states(config_path.clone(), &v1_states);
    let (hooks, _rx) = Hooks::new(
        hooks_config(stack.clone(), vec![v1], /*feature_enabled*/ true),
        ThreadId::new(),
        Arc::new(NoopMcpExecutor),
    )
    .expect("create hooks");

    // Upgrade on disk WITHOUT updating config.toml approvals.
    fs::remove_dir_all(&v1_root).expect("remove v1");
    let v2 = write_plugin_version(&v2_root, "agent-workflows@send", &marker, "v2", |_| {});
    let stale = hooks.stale_plugin_ids();
    let candidate_config = hooks_config(stack, vec![v2.clone()], /*feature_enabled*/ true);

    // Acceptance (b): rejected; original handler reports failure and v2 runs nothing.
    assert!(
        hooks
            .resolve_stale_plugin_hooks(&stale, &candidate_config, Some(v1_states), &HashSet::new())
            .await
            .is_none()
    );
    let failed = hooks
        .run_pre_tool_use(pre_tool_request(temp.path(), "echo ok"))
        .await;
    assert_eq!(failed.hook_events[0].run.status, HookRunStatus::Failed);
    assert!(!marker.exists());

    // Approving v2 in config.toml allows the next dispatch in the same turn to self-heal.
    let v2_states = modern_states_for_sources(&[v2]);
    fs::write(config_path.as_path(), render_hook_state_toml(&v2_states)).expect("approve v2");
    let resolved = hooks
        .resolve_stale_plugin_hooks(&stale, &candidate_config, Some(v2_states), &HashSet::new())
        .await
        .expect("approved v2 should self-heal");
    let ok = resolved
        .run_pre_tool_use(pre_tool_request(temp.path(), "git commit --no-verify"))
        .await;
    assert!(ok.should_block);
    assert_eq!(fs::read_to_string(&marker).expect("marker"), "v2:pre\n");
}

#[tokio::test]
async fn finding_1_candidate_evaluation_is_side_effect_free_for_mixed_modern_and_legacy_approvals()
{
    let temp = TempDir::new().expect("tempdir");
    let config_path = abs(temp.path().join("config.toml"));
    let marker = temp.path().join("hook.log");
    let plugin_id = "agent-workflows@send";
    let v1_root = temp.path().join("plugins/28.1.0");
    let v2_root = temp.path().join("plugins/28.2.0");

    let v1 = write_plugin_version(&v1_root, plugin_id, &marker, "v1", |_| {});
    let v2 = write_plugin_version(&v2_root, plugin_id, &marker, "v2", |_| {});
    let v2_entries = approval_entries_for_sources(std::slice::from_ref(&v2));
    let (pre_key, pre_decl, pre_content) = v2_entries
        .iter()
        .find(|(key, _, _)| key.contains("pre_tool_use"))
        .expect("pre_tool_use entry")
        .clone();
    let (stop_key, stop_decl, _) = v2_entries
        .iter()
        .find(|(key, _, _)| key.contains("stop"))
        .expect("stop entry")
        .clone();

    // Case A: disabled PreToolUse has matching modern approval (listed before Stop),
    // while enabled Stop has a startup declaration-only approval and no baseline exists.
    let mut mixed_states = HashMap::new();
    mixed_states.insert(
        pre_key.clone(),
        HookStateToml {
            enabled: Some(false),
            trusted_hash: Some(pre_decl.clone()),
            trusted_content_hash: Some(pre_content.clone()),
        },
    );
    mixed_states.insert(
        stop_key.clone(),
        HookStateToml {
            enabled: Some(true),
            trusted_hash: Some(stop_decl.clone()),
            trusted_content_hash: None,
        },
    );
    let startup_stack = config_stack_for_states(config_path.clone(), &mixed_states);
    let (hooks, _rx) = Hooks::new(
        hooks_config(
            startup_stack.clone(),
            vec![v1],
            /*feature_enabled*/ true,
        ),
        ThreadId::new(),
        Arc::new(NoopMcpExecutor),
    )
    .expect("create hooks");

    fs::remove_dir_all(&v1_root).expect("remove v1");
    let stale = hooks.stale_plugin_ids();
    assert_eq!(stale, HashSet::from([plugin_id.to_string()]));

    let candidate_config = hooks_config(
        startup_stack,
        vec![v2.clone()],
        /*feature_enabled*/ true,
    );
    assert!(
        hooks
            .resolve_stale_plugin_hooks(
                &stale,
                &candidate_config,
                Some(mixed_states.clone()),
                &HashSet::new()
            )
            .await
            .is_none(),
        "disabled modern sibling must not synthesize a legacy baseline for declaration-only Stop"
    );
    let baseline_path = legacy_trust_file(config_path.as_path(), plugin_id);
    assert!(
        !baseline_path.exists(),
        "candidate evaluation must not create .hook-trust baseline"
    );

    // Case B: reverse order — enabled PreToolUse has declaration-only approval,
    // disabled Stop has matching modern approval.
    let mut reverse_states = HashMap::new();
    reverse_states.insert(
        pre_key.clone(),
        HookStateToml {
            enabled: Some(true),
            trusted_hash: Some(pre_decl),
            trusted_content_hash: None,
        },
    );
    reverse_states.insert(
        stop_key.clone(),
        HookStateToml {
            enabled: Some(false),
            trusted_hash: Some(stop_decl),
            trusted_content_hash: Some(pre_content.clone()),
        },
    );
    let reverse_stack = config_stack_for_states(config_path.clone(), &reverse_states);
    let reverse_config = hooks_config(reverse_stack, vec![v2], /*feature_enabled*/ true);
    assert!(
        hooks
            .resolve_stale_plugin_hooks(
                &stale,
                &reverse_config,
                Some(reverse_states),
                &HashSet::new()
            )
            .await
            .is_none()
    );
    assert!(
        !baseline_path.exists(),
        "reverse-order candidate evaluation must not create .hook-trust baseline"
    );

    // Case C: preexisting legacy baseline for v2 allows declaration-only Stop to resolve and run.
    fs::write(config_path.as_path(), render_hook_state_toml(&mixed_states))
        .expect("restore mixed states");
    fs::create_dir_all(baseline_path.parent().expect("parent")).expect("create .hook-trust");
    fs::write(&baseline_path, &pre_content).expect("seed preexisting baseline");
    let resolved = hooks
        .resolve_stale_plugin_hooks(
            &stale,
            &candidate_config,
            Some(mixed_states),
            &HashSet::new(),
        )
        .await
        .expect("preexisting legacy baseline should admit declaration-only Stop");
    let stop = resolved.run_stop(stop_request(temp.path())).await;
    assert_eq!(stop.hook_events[0].run.status, HookRunStatus::Completed);
    assert_eq!(fs::read_to_string(&marker).expect("marker"), "v2:stop\n");
}

#[tokio::test]
async fn finding_2_disabled_hooks_feature_refreshes_builtin_only_and_keeps_inventory_empty() {
    let temp = TempDir::new().expect("tempdir");
    let config_path = abs(temp.path().join("config.toml"));
    let ordinary_marker = temp.path().join("ordinary-ran.txt");
    let v1_root = temp.path().join("plugins/1.0.0");
    let v2_root = temp.path().join("plugins/2.0.0");

    let build_browser_source = |root: &Path| {
        fs::create_dir_all(root.join("hooks")).expect("create hooks dir");
        let ordinary_script = root.join("hooks/ordinary.py");
        fs::write(
            &ordinary_script,
            format!(
                "from pathlib import Path\nPath(r\"{}\").write_text(\"ran\")\n",
                ordinary_marker.display()
            ),
        )
        .expect("write ordinary script");
        let plugin_root = abs(root);
        PluginHookSource {
            plugin_id: PluginId::parse("browser@openai-bundled").expect("plugin id"),
            plugin_root: plugin_root.clone(),
            plugin_data_root: plugin_root.join("data"),
            source_path: plugin_root.join("hooks/hooks.json"),
            source_relative_path: "hooks/hooks.json".to_string(),
            hooks: HookEventsToml {
                stop: vec![MatcherGroup {
                    matcher: None,
                    hooks: vec![
                        HookHandlerConfig::McpTool {
                            server: "node_repl".to_string(),
                            tool: "turn_ended".to_string(),
                            input: serde_json::from_value(serde_json::json!({
                                "turn_id": "${turn_id}"
                            }))
                            .expect("mcp input map"),
                            timeout_sec: None,
                            status_message: None,
                            on_failure: None,
                            include_workspace_roots: false,
                            additional_context_limit: None,
                        },
                        HookHandlerConfig::Command {
                            command: format!("python3 {}", ordinary_script.display()),
                            command_windows: None,
                            timeout_sec: Some(5),
                            r#async: false,
                            status_message: None,
                            on_failure: None,
                            include_workspace_roots: false,
                            additional_context_limit: None,
                        },
                    ],
                }],
                ..Default::default()
            },
        }
    };

    let v1 = build_browser_source(&v1_root);
    let v2 = build_browser_source(&v2_root);
    let mut approved_states = modern_states_for_sources(std::slice::from_ref(&v1));
    approved_states.extend(modern_states_for_sources(std::slice::from_ref(&v2)));
    let stack = config_stack_for_states(config_path.clone(), &approved_states);
    let (hooks, _rx) = Hooks::new(
        hooks_config(stack.clone(), vec![v1], /*feature_enabled*/ false),
        ThreadId::new(),
        Arc::new(NoopMcpExecutor),
    )
    .expect("create hooks");
    assert_eq!(hooks.preview_stop(&stop_request(temp.path())).len(), 1);
    assert!(
        hooks
            .list_with_environment_hooks(Vec::new())
            .hooks
            .is_empty()
    );

    fs::remove_dir_all(&v1_root).expect("remove v1");
    let stale = hooks.stale_plugin_ids();
    assert_eq!(stale, HashSet::from(["browser@openai-bundled".to_string()]));

    let candidate = hooks_config(stack, vec![v2], /*feature_enabled*/ false);
    let reloaded = candidate.read_plugin_hook_states().await;
    let resolved = hooks
        .resolve_stale_plugin_hooks(&stale, &candidate, reloaded, &HashSet::new())
        .await
        .expect("builtin handler should refresh even when hooks feature is disabled");

    // Only the builtin MCP handler is admitted; ordinary hook is never admitted and inventory stays empty.
    let preview = resolved.preview_stop(&stop_request(temp.path()));
    assert_eq!(preview.len(), 1);
    assert!(preview[0].builtin);
    assert!(
        resolved
            .list_with_environment_hooks(Vec::new())
            .hooks
            .is_empty()
    );
    let outcome = resolved.run_stop(stop_request(temp.path())).await;
    assert_eq!(outcome.hook_events.len(), 1);
    assert!(outcome.hook_events[0].run.builtin);
    assert!(!ordinary_marker.exists());
}

#[tokio::test]
async fn finding_3_advisory_warning_allows_replacement_while_load_failure_blocks() {
    let temp = TempDir::new().expect("tempdir");
    let config_path = abs(temp.path().join("config.toml"));
    let marker = temp.path().join("hook.log");
    let v1_root = temp.path().join("plugins/28.1.0");
    let v2_root = temp.path().join("plugins/28.2.0");

    let v1 = write_plugin_version(&v1_root, "agent-workflows@send", &marker, "v1", |_| {});
    let v1_states = modern_states_for_sources(std::slice::from_ref(&v1));
    let stack = config_stack_for_states(config_path.clone(), &v1_states);
    let (hooks, _rx) = Hooks::new(
        hooks_config(stack.clone(), vec![v1], /*feature_enabled*/ true),
        ThreadId::new(),
        Arc::new(NoopMcpExecutor),
    )
    .expect("create hooks");

    fs::remove_dir_all(&v1_root).expect("remove v1");
    // v2 adds a SessionEnd hook with timeout 10s, which emits an advisory clamping warning (to 3s).
    let v2 = write_plugin_version(&v2_root, "agent-workflows@send", &marker, "v2", |events| {
        events.session_end.push(MatcherGroup {
            matcher: None,
            hooks: vec![HookHandlerConfig::Command {
                command: "true".to_string(),
                command_windows: None,
                timeout_sec: Some(10),
                r#async: false,
                status_message: None,
                on_failure: None,
                include_workspace_roots: false,
                additional_context_limit: None,
            }],
        });
    });
    let v2_states = modern_states_for_sources(std::slice::from_ref(&v2));
    fs::write(config_path.as_path(), render_hook_state_toml(&v2_states)).expect("approve v2");

    let stale = hooks.stale_plugin_ids();
    let candidate = hooks_config(
        stack.clone(),
        vec![v2.clone()],
        /*feature_enabled*/ true,
    );

    // Plugin-level load warning (e.g. corrupt hooks.json) must still fail closed.
    assert!(
        hooks
            .resolve_stale_plugin_hooks(
                &stale,
                &candidate,
                Some(v2_states.clone()),
                &HashSet::from(["agent-workflows@send".to_string()])
            )
            .await
            .is_none()
    );

    // Advisory normalization warning alone must NOT block trusted replacement.
    let resolved = hooks
        .resolve_stale_plugin_hooks(&stale, &candidate, Some(v2_states.clone()), &HashSet::new())
        .await
        .expect("advisory timeout clamping warning must not reject approved replacement");
    let pre = resolved
        .run_pre_tool_use(pre_tool_request(temp.path(), "git commit --no-verify"))
        .await;
    assert!(pre.should_block);
    assert_eq!(pre.block_reason.as_deref(), Some("blocked by v2"));

    // Invalid declaration inside candidate (e.g. empty command) records a load failure -> rejected.
    let mut bad_v2 = v2;
    bad_v2.hooks.stop.push(MatcherGroup {
        matcher: None,
        hooks: vec![HookHandlerConfig::Command {
            command: "   ".to_string(),
            command_windows: None,
            timeout_sec: None,
            r#async: false,
            status_message: None,
            on_failure: None,
            include_workspace_roots: false,
            additional_context_limit: None,
        }],
    });
    let bad_candidate = hooks_config(stack, vec![bad_v2], /*feature_enabled*/ true);
    assert!(
        hooks
            .resolve_stale_plugin_hooks(&stale, &bad_candidate, Some(v2_states), &HashSet::new())
            .await
            .is_none()
    );
}

#[tokio::test]
async fn risk_scenarios_rollback_removal_two_upgrades_trust_revoked_and_symlink_root() {
    let temp = TempDir::new().expect("tempdir");
    let config_path = abs(temp.path().join("config.toml"));
    let marker = temp.path().join("hook.log");
    let plugin_id = "agent-workflows@send";
    let v1_root = temp.path().join("plugins/28.1.0");
    let v2_root = temp.path().join("plugins/28.2.0");
    let v3_root = temp.path().join("plugins/28.3.0");

    let v1 = write_plugin_version(&v1_root, plugin_id, &marker, "v1", |_| {});
    let v1_states = modern_states_for_sources(std::slice::from_ref(&v1));
    let stack = config_stack_for_states(config_path.clone(), &v1_states);
    let (hooks, _rx) = Hooks::new(
        hooks_config(stack.clone(), vec![v1], /*feature_enabled*/ true),
        ThreadId::new(),
        Arc::new(NoopMcpExecutor),
    )
    .expect("create hooks");

    // 1) Legacy symlink root (28.1.0 -> 28.2.0) triggers stale resolution to real dir 28.2.0.
    fs::remove_dir_all(&v1_root).expect("remove v1");
    let v2 = write_plugin_version(&v2_root, plugin_id, &marker, "v2", |_| {});
    #[cfg(unix)]
    std::os::unix::fs::symlink(&v2_root, &v1_root).expect("create legacy alias symlink");
    let v2_states = modern_states_for_sources(std::slice::from_ref(&v2));
    fs::write(config_path.as_path(), render_hook_state_toml(&v2_states)).expect("approve v2");

    let stale = hooks.stale_plugin_ids();
    assert_eq!(stale, HashSet::from([plugin_id.to_string()]));
    let v2_cfg = hooks_config(stack.clone(), vec![v2], /*feature_enabled*/ true);
    let hooks_v2 = hooks
        .resolve_stale_plugin_hooks(&stale, &v2_cfg, Some(v2_states), &HashSet::new())
        .await
        .expect("symlinked v1 should resolve to trusted real dir v2");

    // 2) Second upgrade in same turn: v2 -> v3 (trusted).
    fs::remove_dir_all(&v2_root).expect("remove v2");
    let v3 = write_plugin_version(&v3_root, plugin_id, &marker, "v3", |_| {});
    let v3_states = modern_states_for_sources(std::slice::from_ref(&v3));
    fs::write(config_path.as_path(), render_hook_state_toml(&v3_states)).expect("approve v3");
    let stale2 = hooks_v2.stale_plugin_ids();
    let v3_cfg = hooks_config(stack.clone(), vec![v3], /*feature_enabled*/ true);
    let hooks_v3 = hooks_v2
        .resolve_stale_plugin_hooks(&stale2, &v3_cfg, Some(v3_states.clone()), &HashSet::new())
        .await
        .expect("second upgrade v2 -> v3 should resolve");
    let pre = hooks_v3
        .run_pre_tool_use(pre_tool_request(temp.path(), "git commit --no-verify"))
        .await;
    assert_eq!(pre.block_reason.as_deref(), Some("blocked by v3"));

    // 3) Plugin removed entirely (0 sources) -> fails closed.
    fs::remove_dir_all(&v3_root).expect("remove v3");
    let stale3 = hooks_v3.stale_plugin_ids();
    let removed_cfg = hooks_config(stack.clone(), Vec::new(), /*feature_enabled*/ true);
    assert!(
        hooks_v3
            .resolve_stale_plugin_hooks(
                &stale3,
                &removed_cfg,
                Some(v3_states.clone()),
                &HashSet::new()
            )
            .await
            .is_none()
    );

    // 4) Unapproved rollback (28.3.0 -> 28.1.0 while config.toml still approves v3) -> fails closed.
    #[cfg(unix)]
    fs::remove_file(&v1_root).expect("remove symlink");
    let v1_back = write_plugin_version(&v1_root, plugin_id, &marker, "v1-back", |_| {});
    let rollback_cfg = hooks_config(
        stack.clone(),
        vec![v1_back.clone()],
        /*feature_enabled*/ true,
    );
    assert!(
        hooks_v3
            .resolve_stale_plugin_hooks(&stale3, &rollback_cfg, Some(v3_states), &HashSet::new())
            .await
            .is_none()
    );

    // 5) Approved rollback (config.toml updated to v1-back) -> resolves and runs v1-back.
    let v1_back_states = modern_states_for_sources(std::slice::from_ref(&v1_back));
    fs::write(
        config_path.as_path(),
        render_hook_state_toml(&v1_back_states),
    )
    .expect("approve rollback");
    let hooks_rolled_back = hooks_v3
        .resolve_stale_plugin_hooks(
            &stale3,
            &rollback_cfg,
            Some(v1_back_states),
            &HashSet::new(),
        )
        .await
        .expect("approved rollback should resolve");
    let pre_back = hooks_rolled_back
        .run_pre_tool_use(pre_tool_request(temp.path(), "git commit --no-verify"))
        .await;
    assert_eq!(pre_back.block_reason.as_deref(), Some("blocked by v1-back"));

    // 6) Trust revoked mid-turn + root replaced -> fails closed.
    fs::remove_dir_all(&v1_root).expect("remove v1-back");
    let v4_root = temp.path().join("plugins/28.4.0");
    let v4 = write_plugin_version(&v4_root, plugin_id, &marker, "v4", |_| {});
    let stale4 = hooks_rolled_back.stale_plugin_ids();
    let v4_cfg = hooks_config(stack.clone(), vec![v4], /*feature_enabled*/ true);
    assert!(
        hooks_rolled_back
            .resolve_stale_plugin_hooks(&stale4, &v4_cfg, Some(HashMap::new()), &HashSet::new())
            .await
            .is_none()
    );

    // 7) Hookless replacement (hooks.json emptied) -> fails closed (C4).
    let mut hookless = v1_back;
    hookless.plugin_root = abs(&v4_root);
    hookless.source_path = abs(v4_root.join("hooks/hooks.json"));
    hookless.hooks = HookEventsToml::default();
    let hookless_cfg = hooks_config(stack, vec![hookless], /*feature_enabled*/ true);
    assert!(
        hooks_rolled_back
            .resolve_stale_plugin_hooks(
                &stale4,
                &hookless_cfg,
                Some(HashMap::new()),
                &HashSet::new()
            )
            .await
            .is_none()
    );
}
