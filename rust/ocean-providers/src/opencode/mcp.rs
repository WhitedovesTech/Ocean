//! OpenCode 2 MCP server naming and permission rules matching
//! `packages/provider-opencode/src/server/v2/adapter.ts`.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionRule {
    pub action: String,
    pub resource: String,
    pub effect: String,
}

fn rule(action: impl Into<String>, resource: impl Into<String>, effect: &str) -> PermissionRule {
    PermissionRule {
        action: action.into(),
        resource: resource.into(),
        effect: effect.into(),
    }
}

fn sha256_hex_prefix(input: &str, hex_len: usize) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(hex_len);
    for byte in digest {
        if out.len() >= hex_len {
            break;
        }
        out.push_str(&format!("{byte:02x}"));
    }
    out.truncate(hex_len);
    out
}

/// Short hashed server name (`ocean-<16 hex>`) so `<server>_<tool>` stays under 64 chars.
pub fn ocean_mcp_server_name(thread_id: &str) -> String {
    format!("ocean-{}", sha256_hex_prefix(thread_id, 16))
}

/// Per-thread prefix (`oceanu-<8 hex>`) for the user's MCP servers in a shared directory.
pub fn user_mcp_server_prefix(thread_id: &str) -> String {
    format!("oceanu-{}", sha256_hex_prefix(thread_id, 8))
}

/// Registered name for one user MCP server, bounded to 61 chars (under OpenCode's 64 limit).
pub fn user_mcp_server_name(thread_id: &str, server_name: &str) -> String {
    let prefix = user_mcp_server_prefix(thread_id);
    let sanitized: String = server_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let full = format!("{prefix}-{sanitized}");
    full.chars().take(61).collect()
}

/// Permission rules isolating each thread's Ocean and user MCP servers in a shared directory.
/// Longer patterns go last because OpenCode evaluates last-match-wins.
pub fn mcp_rules(
    ocean_server: Option<&str>,
    user_servers: &[String],
    stale_user_servers: &[String],
) -> Vec<PermissionRule> {
    let mut rules = Vec::new();
    if let Some(name) = ocean_server {
        rules.push(rule("ocean-*", "*", "deny"));
        rules.push(rule(format!("{name}_*"), "*", "allow"));
    }
    if ocean_server.is_some() || !user_servers.is_empty() || !stale_user_servers.is_empty() {
        rules.push(rule("oceanu-*", "*", "deny"));
    }
    let mut specific: Vec<PermissionRule> = user_servers
        .iter()
        .map(|name| rule(format!("{name}_*"), "*", "allow"))
        .chain(
            stale_user_servers
                .iter()
                .map(|name| rule(format!("{name}_*"), "*", "deny")),
        )
        .collect();
    specific.sort_by_key(|r| r.action.len());
    rules.extend(specific);
    rules
}

/// Stored OpenCode code jobs also use the session permissions. Keep `automation.list` available.
pub fn native_scheduler_denials() -> Vec<PermissionRule> {
    ["create", "update", "pause", "resume", "delete"]
        .into_iter()
        .map(|tool| rule(format!("automation_{tool}"), "*", "deny"))
        .collect()
}

/// Builds the full OpenCode 2 session permission rule list for a runtime mode, workspace roots,
/// session grants (from "accept for session/always"), MCP isolation, and disabled skills.
#[allow(clippy::too_many_arguments)]
pub fn session_rules(
    runtime_mode: &str,
    extra_roots: &[String],
    grants: &[PermissionRule],
    plan: bool,
    paths: &[PermissionRule],
    ocean_server: Option<&str>,
    user_servers: &[String],
    stale_user_servers: &[String],
    disabled_skills: &[String],
    deny_native_scheduler: bool,
) -> Vec<PermissionRule> {
    let mut rules = Vec::new();
    if runtime_mode == "full-access" {
        rules.push(rule("*", "*", "allow"));
    } else {
        rules.push(rule("shell", "*", "ask"));
        rules.push(rule(
            "edit",
            "*",
            if runtime_mode == "auto-accept-edits" {
                "allow"
            } else {
                "ask"
            },
        ));
        rules.push(rule("external_directory", "*", "ask"));
        for root in extra_roots {
            // A glob character would allow sibling folders, so keep asking on such roots.
            if !root.contains('*') && !root.contains('?') {
                let inside = format!("{}/*", root.strip_suffix('/').unwrap_or(root));
                rules.push(rule("external_directory", inside, "allow"));
            }
        }
    }
    if runtime_mode != "full-access" {
        rules.extend_from_slice(grants);
    }
    // Node's order: the last matching rule wins. Plan mode may still edit what
    // the plan agent's own paths allow.
    if plan {
        rules.push(rule("edit", "*", "deny"));
    }
    rules.extend_from_slice(paths);
    rules.extend(mcp_rules(ocean_server, user_servers, stale_user_servers));
    if deny_native_scheduler {
        rules.extend(native_scheduler_denials());
    }
    for skill in disabled_skills {
        rules.push(rule("skill", skill.clone(), "deny"));
    }
    rules
}

/// Records `"acceptForSession"` / `"acceptAlways"` grants without duplicating existing entries.
pub fn record_session_grants(
    grants: &mut Vec<PermissionRule>,
    action: &str,
    save_resources: &[String],
) -> bool {
    let mut added = false;
    for resource in save_resources {
        if !grants
            .iter()
            .any(|g| g.action == action && g.resource == *resource)
        {
            grants.push(rule(action, resource.clone(), "allow"));
            added = true;
        }
    }
    added
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_mcp_names_and_orders_specific_rules_last() {
        let ocean = ocean_mcp_server_name("thread-1");
        assert!(ocean.starts_with("ocean-"));
        assert_eq!(ocean.len(), 22);
        let user_prefix = user_mcp_server_prefix("thread-1");
        assert!(user_prefix.starts_with("oceanu-"));
        assert_eq!(user_prefix.len(), 15);
        assert!(user_mcp_server_name("thread-1", &"a".repeat(80)).len() <= 61);

        let rules = mcp_rules(
            Some(&ocean),
            &["oceanu-1-docs_wiki".into()],
            &["oceanu-1-docs".into()],
        );
        assert_eq!(rules[0].action, "ocean-*");
        assert_eq!(rules[0].effect, "deny");
        assert_eq!(rules[1].action, format!("{ocean}_*"));
        assert_eq!(rules[1].effect, "allow");
        assert_eq!(rules[2].action, "oceanu-*");
        assert_eq!(rules[2].effect, "deny");
        // Longer `docs_wiki` rule must come after `docs` so it wins.
        assert_eq!(rules[3].action, "oceanu-1-docs_*");
        assert_eq!(rules[3].effect, "deny");
        assert_eq!(rules[4].action, "oceanu-1-docs_wiki_*");
        assert_eq!(rules[4].effect, "allow");
    }

    #[test]
    fn filters_glob_extra_roots_and_deduplicates_grants() {
        let mut grants = Vec::new();
        assert!(record_session_grants(
            &mut grants,
            "shell",
            &["echo *".into()]
        ));
        assert!(!record_session_grants(
            &mut grants,
            "shell",
            &["echo *".into()]
        ));
        let rules = session_rules(
            "approval-required",
            &["/safe/root".into(), "/bad/*/root".into()],
            &grants,
            false,
            &[],
            None,
            &[],
            &[],
            &["secret-skill".into()],
            true,
        );
        assert!(
            rules
                .iter()
                .any(|r| r.resource == "/safe/root/*" && r.effect == "allow")
        );
        assert!(!rules.iter().any(|r| r.resource.starts_with("/bad/")));
        assert!(
            rules
                .iter()
                .any(|r| r.action == "skill" && r.resource == "secret-skill" && r.effect == "deny")
        );
        for action in [
            "automation_create",
            "automation_update",
            "automation_pause",
            "automation_resume",
            "automation_delete",
        ] {
            assert!(
                rules
                    .iter()
                    .any(|r| r.action == action && r.resource == "*" && r.effect == "deny"),
                "missing deny rule for {action}"
            );
        }
        let external_rules = session_rules(
            "approval-required",
            &[],
            &[],
            false,
            &[],
            None,
            &[],
            &[],
            &[],
            false,
        );
        assert!(
            !external_rules
                .iter()
                .any(|r| r.action.starts_with("automation_"))
        );

        // The list Node's adapter test expects of a managed server.
        let owned = session_rules(
            "full-access",
            &[],
            &[],
            false,
            &[],
            Some("ocean-own"),
            &[],
            &[],
            &["x".into()],
            true,
        );
        let actions: Vec<_> = owned.iter().map(|r| r.action.as_str()).collect();
        assert_eq!(
            actions,
            [
                "*",
                "ocean-*",
                "ocean-own_*",
                "oceanu-*",
                "automation_create",
                "automation_update",
                "automation_pause",
                "automation_resume",
                "automation_delete",
                "skill",
            ]
        );
    }
}
