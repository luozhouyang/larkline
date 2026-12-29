use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

fn crate_dir(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../").join(name)
}

fn dependencies_in(name: &str, sections: &[&str]) -> BTreeSet<String> {
    let manifest = crate_dir(name).join("Cargo.toml");
    let text = fs::read_to_string(&manifest).expect("read Cargo.toml");
    let mut in_deps = false;
    let mut deps = BTreeSet::new();
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_deps = sections.contains(&line);
            continue;
        }
        if in_deps
            && !line.is_empty()
            && !line.starts_with('#')
            && let Some((key, _)) = line.split_once('=')
        {
            let key = key.trim().split('.').next().unwrap_or_default();
            deps.insert(key.to_string());
        }
    }
    deps
}

fn dependencies(name: &str) -> BTreeSet<String> {
    dependencies_in(name, &["[dependencies]", "[dev-dependencies]"])
}

fn normal_dependencies(name: &str) -> BTreeSet<String> {
    dependencies_in(name, &["[dependencies]"])
}

#[test]
fn final_workspace_has_expected_crates_and_no_bridge() {
    let expected = [
        "larkline-agent",
        "larkline-cli",
        "larkline-comments",
        "larkline-contract",
        "larkline-core",
        "larkline-i18n",
        "larkline-kernel",
        "larkline-lark",
        "larkline-meeting",
        "larkline-persistence",
    ];
    let mut actual = fs::read_dir(crate_dir("..").join("crates"))
        .expect("read crates directory")
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with("larkline-"))
        .collect::<Vec<_>>();
    actual.sort();
    assert_eq!(
        actual, expected,
        "workspace must contain exactly the expected crates"
    );
    for name in expected {
        assert!(
            crate_dir(name).join("Cargo.toml").exists(),
            "missing crate {name}"
        );
    }
    assert!(!crate_dir("larkline-bridge").exists());
    let workspace = fs::read_to_string(crate_dir("..").join("Cargo.toml")).unwrap();
    assert!(!workspace.contains("larkline-bridge"));
    for name in expected {
        assert!(
            !dependencies(name).contains("larkline-bridge"),
            "{name} still depends on bridge"
        );
    }
}

#[test]
fn kernel_stays_pure() {
    assert!(crate_dir("larkline-kernel").join("Cargo.toml").exists());
    let deps = dependencies("larkline-kernel");
    for banned in [
        "larkline-core",
        "larkline-contract",
        "larkline-agent",
        "larkline-lark",
        "larkline-cli",
        "larkline-meeting",
        "larkline-comments",
        "larkline-persistence",
        "lark-channel",
        "agent-client-protocol",
        "reqwest",
        "tokio",
    ] {
        assert!(!deps.contains(banned), "kernel must not depend on {banned}");
    }
}

#[test]
fn ports_belong_to_contract_not_kernel() {
    assert!(
        !crate_dir("larkline-kernel").join("src/ports").exists(),
        "kernel must stay free of adapter/infrastructure ports"
    );
    assert!(
        crate_dir("larkline-contract")
            .join("src/ports/time.rs")
            .exists(),
        "time port must live in larkline-contract"
    );
}

#[test]
fn core_has_flat_feature_modules() {
    let core = crate_dir("larkline-core");
    assert!(
        !core.join("src/application").exists(),
        "core crate root is the application layer; do not nest an application module"
    );
    assert!(
        !core.join("src/domain").exists(),
        "shared domain primitives belong in larkline-kernel, not larkline-core"
    );
    for forbidden in [
        "src/run",
        "src/events",
        "src/outbox.rs",
        "src/recovery.rs",
        "src/retention.rs",
        "src/queue.rs",
        "src/locale.rs",
        "src/owner.rs",
        "src/path.rs",
        "src/reply.rs",
        "src/cot",
        "src/task.rs",
        "src/workspace_policy.rs",
        "src/keepalive",
    ] {
        assert!(
            !core.join(forbidden).exists(),
            "obsolete core module layout must not return: {forbidden}"
        );
    }
    for required in [
        "src/commands/mod.rs",
        "src/chat/mod.rs",
        "src/chat/locale.rs",
        "src/chat/owner.rs",
        "src/chat/path.rs",
        "src/chat/pending_queue.rs",
        "src/execution/mod.rs",
        "src/execution/cot/mod.rs",
        "src/execution/prompt.rs",
        "src/execution/reaction.rs",
        "src/execution/render.rs",
        "src/execution/state.rs",
        "src/execution/task.rs",
        "src/execution/watchdog.rs",
        "src/execution/workspace_policy.rs",
        "src/durable/mod.rs",
        "src/durable/events/mod.rs",
        "src/agent_runtime/mod.rs",
        "src/presentation/reply.rs",
    ] {
        assert!(
            core.join(required).exists(),
            "missing core module {required}"
        );
    }
}

#[test]
fn core_has_no_layer_facade_references() {
    let core = crate_dir("larkline-core");
    let mut stack = vec![core.join("src")];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                let text = fs::read_to_string(path).unwrap();
                for banned in [
                    "crate::domain",
                    "crate::application",
                    "larkline_core::application",
                ] {
                    assert!(
                        !text.contains(banned),
                        "core must not reference layer facade `{banned}`"
                    );
                }
            }
        }
    }
}

#[test]
fn test_modules_follow_rust_layout() {
    let root = crate_dir("..").join("crates");
    let mut stack = vec![root];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.is_dir() {
                if path.file_name().and_then(|name| name.to_str()) == Some(".git") {
                    continue;
                }
                stack.push(path);
                continue;
            }
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if name.ends_with("_tests.rs") {
                panic!(
                    "test modules should not use a `_tests.rs` suffix: {}",
                    path.display()
                );
            }
            if name == "mod.rs"
                && path
                    .parent()
                    .and_then(|parent| parent.file_name())
                    .and_then(|parent| parent.to_str())
                    == Some("tests")
            {
                panic!(
                    "test entrypoints should use `tests.rs`, not `tests/mod.rs`: {}",
                    path.display()
                );
            }
        }
    }
}

#[test]
fn runtime_governance_lives_in_core_and_agent_runtime_is_split() {
    let core = crate_dir("larkline-core");
    let agent = crate_dir("larkline-agent");
    let cli = crate_dir("larkline-cli");
    assert!(
        cli.join("src/runtime/keepalive/mod.rs").exists(),
        "connection keepalive belongs to the CLI runtime host"
    );
    assert!(
        core.join("src/agent_runtime/mod.rs").exists(),
        "runtime governance must live in larkline-core/src/agent_runtime"
    );
    assert!(
        core.join("src/agent_runtime/managed.rs").exists(),
        "managed AgentRuntime wrapper must live in larkline-core/src/agent_runtime"
    );
    for obsolete in [
        "src/runtime_manager/mod.rs",
        "src/runtime_manager",
        "src/managed_runtime.rs",
    ] {
        assert!(
            !core.join(obsolete).exists(),
            "obsolete runtime layout must not return: {obsolete}"
        );
    }
    assert!(
        !agent.join("src/runtime_manager.rs").exists()
            && !agent.join("src/runtime_manager").exists(),
        "larkline-agent must not own runtime lifecycle governance"
    );
    assert!(
        !agent.join("src/runtime.rs").exists() && !agent.join("src/runtime").exists(),
        "agent provider runtime must live in provider_runtime"
    );
    for required in [
        "src/provider_runtime/mod.rs",
        "src/provider_runtime/launch.rs",
        "src/provider_runtime/history.rs",
    ] {
        assert!(
            agent.join(required).exists(),
            "missing split agent runtime file {required}"
        );
    }
    assert!(
        !normal_dependencies("larkline-agent").contains("larkline-core"),
        "provider adapters must not depend on core at runtime"
    );
}

#[test]
fn core_commands_are_organized_by_theme() {
    let commands = crate_dir("larkline-core").join("src/commands");
    for removed in ["admin", "dev", "extensions"] {
        assert!(
            !commands.join(removed).exists(),
            "generic command grouping `{removed}` must not return"
        );
    }
    assert!(
        !commands.join("parser.rs").exists(),
        "command parsers belong to command modules, not one central parser.rs"
    );
    for removed in ["session.rs", "agent.rs", "workspace.rs", "new_session"] {
        assert!(
            !commands.join(removed).exists(),
            "commands must be grouped by theme instead of flat root `{removed}`"
        );
    }
    for removed in ["session_support.rs", "workspace/alias.rs", "new_session"] {
        assert!(
            !commands.join(removed).exists(),
            "obsolete command layout must not return: {removed}"
        );
    }
    assert!(
        !crate_dir("larkline-core").join("src/new_session").exists(),
        "the /new wizard belongs to commands/session/new"
    );
    assert!(
        !crate_dir("larkline-core")
            .join("src/workspace_alias.rs")
            .exists(),
        "workspace alias helpers belong to commands/workspace/mod.rs"
    );
    for required in [
        "session/mod.rs",
        "session/new/mod.rs",
        "session/new/command.rs",
        "session/new/state.rs",
        "session/new/wizard.rs",
        "session/resume.rs",
        "session/clear.rs",
        "session/compact.rs",
        "session/model.rs",
        "session/effort.rs",
        "session/timeout.rs",
        "session/context.rs",
        "session/usage.rs",
        "session/fork.rs",
        "session/export.rs",
        "session/plan.rs",
        "session/undo.rs",
        "agent/mod.rs",
        "agent/agents.rs",
        "agent/permissions.rs",
        "agent/mcp.rs",
        "agent/skills.rs",
        "agent/memory.rs",
        "workspace/mod.rs",
        "workspace/cd.rs",
        "coding/mod.rs",
        "coding/diff.rs",
        "coding/git.rs",
        "coding/review.rs",
        "coding/pr.rs",
        "coding/ci.rs",
        "coding/checks.rs",
        "coding/task.rs",
        "coding/project.rs",
        "coding/init.rs",
        "settings/mod.rs",
        "settings/account.rs",
        "settings/config.rs",
        "settings/access.rs",
        "settings/invite.rs",
        "settings/remove.rs",
        "settings/language.rs",
        "ops/mod.rs",
        "ops/doctor.rs",
        "ops/ps.rs",
        "ops/reconnect.rs",
        "ops/exit.rs",
    ] {
        assert!(
            commands.join(required).exists(),
            "missing themed command module {required}"
        );
    }
}

#[test]
fn adapter_crates_never_depend_on_core_even_for_tests() {
    for name in [
        "larkline-kernel",
        "larkline-contract",
        "larkline-i18n",
        "larkline-agent",
        "larkline-lark",
        "larkline-persistence",
    ] {
        assert!(
            !dependencies(name).contains("larkline-core"),
            "{name} must not depend on larkline-core, including dev-dependencies"
        );
    }
}

#[test]
fn core_keeps_adapter_dependencies_out() {
    let deps = dependencies("larkline-core");
    for banned in [
        "larkline-lark",
        "larkline-agent",
        "larkline-bridge",
        "larkline-cli",
        "larkline-meeting",
        "larkline-comments",
        "larkline-persistence",
        "lark-channel",
        "agent-client-protocol",
        "reqwest",
    ] {
        assert!(!deps.contains(banned), "core must not depend on {banned}");
    }
}

#[test]
fn lark_and_agent_only_depend_inward() {
    for crate_name in ["larkline-lark", "larkline-agent"] {
        let deps = dependencies(crate_name);
        for banned in ["larkline-bridge", "larkline-cli"] {
            assert!(
                !deps.contains(banned),
                "{crate_name} must not depend on {banned}"
            );
        }
    }
    let agent = dependencies("larkline-agent");
    for banned in [
        "larkline-lark",
        "larkline-meeting",
        "larkline-comments",
        "larkline-persistence",
    ] {
        assert!(
            !agent.contains(banned),
            "larkline-agent must not depend on {banned}"
        );
    }
    let lark = dependencies("larkline-lark");
    for banned in ["larkline-agent", "larkline-persistence"] {
        assert!(
            !lark.contains(banned),
            "larkline-lark must not depend on {banned}"
        );
    }
    let persistence = dependencies("larkline-persistence");
    for banned in [
        "larkline-lark",
        "larkline-agent",
        "larkline-meeting",
        "larkline-comments",
    ] {
        assert!(
            !persistence.contains(banned),
            "larkline-persistence must not depend on {banned}"
        );
    }
}

#[test]
fn core_and_context_dependencies_stay_inward() {
    let core_deps = dependencies("larkline-core");
    for banned in [
        "larkline-lark",
        "larkline-agent",
        "larkline-meeting",
        "larkline-comments",
        "larkline-persistence",
        "larkline-cli",
        "larkline-bridge",
    ] {
        assert!(
            !core_deps.contains(banned),
            "core must not depend on {banned}"
        );
    }
    for name in ["larkline-meeting", "larkline-comments"] {
        let deps = dependencies(name);
        assert!(deps.contains("larkline-core"), "{name} must depend on core");
        assert!(
            deps.contains("larkline-kernel"),
            "{name} must depend on kernel"
        );
        for banned in [
            "larkline-lark",
            "larkline-agent",
            "larkline-persistence",
            "larkline-bridge",
            "larkline-cli",
        ] {
            assert!(!deps.contains(banned), "{name} must not depend on {banned}");
        }
    }
    let core_deps = normal_dependencies("larkline-core");
    assert!(
        core_deps.contains("larkline-contract"),
        "core must depend on contract"
    );
    for name in ["larkline-agent", "larkline-lark", "larkline-persistence"] {
        let deps = normal_dependencies(name);
        assert!(
            deps.contains("larkline-contract"),
            "{name} must depend on contract"
        );
        assert!(
            deps.contains("larkline-kernel"),
            "{name} must depend on kernel"
        );
        assert!(
            !deps.contains("larkline-core"),
            "{name} must not depend on core in production"
        );
        for banned in ["larkline-bridge", "larkline-cli"] {
            assert!(!deps.contains(banned), "{name} must not depend on {banned}");
        }
    }
    let cli_deps = normal_dependencies("larkline-cli");
    for required in [
        "larkline-kernel",
        "larkline-contract",
        "larkline-core",
        "larkline-persistence",
        "larkline-agent",
        "larkline-lark",
        "larkline-meeting",
        "larkline-comments",
    ] {
        assert!(cli_deps.contains(required), "cli must compose {required}");
    }
}

#[test]
fn contract_stays_pure_and_depends_on_kernel() {
    let deps = normal_dependencies("larkline-contract");
    assert!(
        deps.contains("larkline-kernel"),
        "contract must depend on kernel"
    );
    for banned in [
        "larkline-core",
        "larkline-agent",
        "larkline-lark",
        "larkline-meeting",
        "larkline-comments",
        "larkline-persistence",
        "larkline-cli",
        "lark-channel",
        "agent-client-protocol",
        "reqwest",
        "tokio",
    ] {
        assert!(
            !deps.contains(banned),
            "contract must not depend on {banned}"
        );
    }
    let contract = crate_dir("larkline-contract");
    let mut stack = vec![contract.join("src")];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                let text = fs::read_to_string(path).unwrap();
                for banned in [
                    "larkline_core",
                    "larkline_lark",
                    "larkline_agent",
                    "larkline_meeting",
                    "larkline_comments",
                    "larkline_persistence",
                    "larkline_cli",
                    "larkline_bridge",
                ] {
                    assert!(
                        !text.contains(banned),
                        "contract source references {banned}"
                    );
                }
            }
        }
    }
}

#[test]
fn core_source_does_not_reference_adapters_or_contexts() {
    let core = crate_dir("larkline-core");
    let mut stack = vec![core.join("src")];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                let text = fs::read_to_string(path).unwrap();
                for banned in [
                    "larkline_bridge",
                    "larkline_lark",
                    "larkline_agent",
                    "larkline_meeting",
                    "larkline_comments",
                    "larkline_persistence",
                ] {
                    assert!(!text.contains(banned), "core source references {banned}");
                }
            }
        }
    }
}

#[test]
fn kernel_source_does_not_reference_adapters_or_io() {
    let kernel = crate_dir("larkline-kernel");
    let mut stack = vec![kernel.join("src")];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                let text = fs::read_to_string(path).unwrap();
                for banned in [
                    "larkline_bridge",
                    "larkline_lark",
                    "larkline_agent",
                    "larkline_core",
                    "larkline_contract",
                    "larkline_meeting",
                    "larkline_comments",
                    "larkline_persistence",
                    "lark_channel",
                    "agent_client_protocol",
                    "reqwest",
                    "tokio::",
                ] {
                    assert!(!text.contains(banned), "kernel source references {banned}");
                }
            }
        }
    }
}

#[test]
fn renderers_resolve_localizer_at_boundaries_not_raw_locale_helpers() {
    let root = crate_dir("..").join("crates");
    for crate_name in [
        "larkline-core",
        "larkline-contract",
        "larkline-lark",
        "larkline-comments",
        "larkline-meeting",
        "larkline-cli",
    ] {
        let mut stack = vec![crate_dir(crate_name).join("src")];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                    continue;
                }
                let text = fs::read_to_string(&path).unwrap();
                for banned in [
                    "larkline_i18n::translate_text(",
                    "translate_text(",
                    "locale.text(",
                    "Localizer::text",
                    "larkline_i18n::t(",
                    "display_locale_for_scope(",
                ] {
                    assert!(
                        !text.contains(banned),
                        "{} uses raw locale helper `{banned}`; resolve a Localizer at the boundary instead",
                        path.display()
                    );
                }
            }
        }
    }
    assert!(root.exists());
}

#[test]
fn provider_identity_is_open_string_not_closed_agent_kind_enum() {
    for name in [
        "larkline-kernel",
        "larkline-contract",
        "larkline-core",
        "larkline-agent",
        "larkline-persistence",
        "larkline-cli",
        "larkline-lark",
        "larkline-meeting",
        "larkline-comments",
    ] {
        let root = crate_dir(name).join("src");
        let mut stack = vec![root];
        while let Some(dir) = stack.pop() {
            for entry in fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
                    let text = fs::read_to_string(&path).unwrap();
                    assert!(
                        !text.contains("AgentKind"),
                        "closed AgentKind enum must not return: {}",
                        path.display()
                    );
                }
            }
        }
    }
}
