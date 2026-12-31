use ocean_contracts::{
    contract_fields::{NonEmptyVec, Nullable, Opt, OptNullable, ScriptRunCommand},
    generated_contracts::{
        AuthBrowserSessionRequest, AuthWebSocketTicketParams, AuthWebSocketTicketResult,
        EnvironmentAuthInvalidError, EnvironmentAuthorizationError, OrchestrationV2ShellSnapshot,
        RPC_COVERED_COUNT, RPC_DYNAMIC_SCOPE_METHODS, RPC_METHOD_COUNT, RPC_REQUIRED_SCOPES,
        required_scope_for_rpc_method,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

#[derive(Debug, Deserialize)]
struct CrossCheckCase {
    id: String,
    schema: String,
    input: Value,
    #[serde(rename = "expectValid")]
    expect_valid: bool,
    note: String,
}

fn check_decode<T: for<'de> Deserialize<'de>>(value: &Value) -> bool {
    serde_json::from_value::<T>(value.clone()).is_ok()
}

#[test]
fn generated_contracts_cover_every_method_and_scope() {
    assert_eq!(RPC_METHOD_COUNT, 278);
    assert_eq!(RPC_COVERED_COUNT, 278);
    assert_eq!(RPC_REQUIRED_SCOPES.len(), 278);
    assert_eq!(
        required_scope_for_rpc_method("orchestration.subscribeThread"),
        Some("orchestration:read")
    );
    assert_eq!(
        required_scope_for_rpc_method("orchestration.dispatchCommand"),
        Some("orchestration:operate")
    );
    assert_eq!(
        required_scope_for_rpc_method("subscribeAuthAccess"),
        Some("access:read")
    );
    assert_eq!(
        required_scope_for_rpc_method("server.updateSettings"),
        Some("settings:write")
    );
    assert_eq!(required_scope_for_rpc_method("does.not.exist"), None);
    assert!(RPC_DYNAMIC_SCOPE_METHODS.contains(&"assets.createUrl"));
    assert!(RPC_DYNAMIC_SCOPE_METHODS.contains(&"server.updateSettings"));
}

#[test]
fn crosscheck_examples_match_effect_schema_in_rust() -> TestResult {
    let raw = include_str!("../../ocean-contracts/contracts/crosscheck_examples.json");
    let cases: Vec<CrossCheckCase> = serde_json::from_str(raw)?;
    assert_eq!(cases.len(), 17);

    for case in &cases {
        let actual_valid = match case.schema.as_str() {
            "AuthBrowserSessionRequest" => check_decode::<AuthBrowserSessionRequest>(&case.input),
            "EnvironmentAuthInvalidError" => {
                check_decode::<EnvironmentAuthInvalidError>(&case.input)
            }
            "EnvironmentAuthorizationError" => {
                check_decode::<EnvironmentAuthorizationError>(&case.input)
            }
            "OrchestrationV2ShellSnapshot" => {
                check_decode::<OrchestrationV2ShellSnapshot>(&case.input)
            }
            "AuthWebSocketTicketParams" => check_decode::<AuthWebSocketTicketParams>(&case.input),
            "AuthWebSocketTicketResult" => check_decode::<AuthWebSocketTicketResult>(&case.input),
            other => {
                return Err(
                    format!("unexpected schema in crosscheck case {}: {other}", case.id).into(),
                );
            }
        };
        assert_eq!(
            actual_valid, case.expect_valid,
            "case {} ({}): expected valid={}, got {actual_valid} for {}",
            case.id, case.note, case.expect_valid, case.input
        );
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PatchSample {
    #[serde(default, skip_serializing_if = "Opt::is_absent")]
    opt_only: Opt<String>,
    req_nullable: Nullable<String>,
    #[serde(default, skip_serializing_if = "OptNullable::is_absent")]
    patch: OptNullable<String>,
}

#[test]
fn contract_field_wrappers_distinguish_missing_vs_null() -> TestResult {
    let parsed: PatchSample = serde_json::from_value(json!({ "req_nullable": null }))?;
    assert_eq!(parsed.opt_only, Opt::Absent);
    assert_eq!(parsed.req_nullable, Nullable::Null);
    assert_eq!(parsed.patch, OptNullable::Absent);
    assert_eq!(
        serde_json::to_value(&parsed)?,
        json!({ "req_nullable": null })
    );

    let parsed_null: PatchSample =
        serde_json::from_value(json!({ "req_nullable": "ok", "patch": null }))?;
    assert_eq!(parsed_null.patch, OptNullable::Null);
    assert_eq!(
        serde_json::to_value(&parsed_null)?,
        json!({ "req_nullable": "ok", "patch": null })
    );

    assert!(serde_json::from_value::<PatchSample>(json!({})).is_err());
    assert!(serde_json::from_str::<PatchSample>("{}").is_err());

    assert!(
        serde_json::from_value::<PatchSample>(json!({ "req_nullable": null, "opt_only": null }))
            .is_err()
    );

    assert!(serde_json::from_value::<ScriptRunCommand>(json!("script.dev.run")).is_ok());
    assert!(serde_json::from_value::<ScriptRunCommand>(json!("other.dev.run")).is_err());
    assert!(serde_json::from_value::<NonEmptyVec<String>>(json!(["a"])).is_ok());
    assert!(serde_json::from_value::<NonEmptyVec<String>>(json!([])).is_err());
    Ok(())
}
