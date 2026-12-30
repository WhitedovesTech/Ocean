//! `ocean_thread_configure` and `ocean_thread_group`, as the thread toolkit's
//! handlers.

use serde_json::{Value, json};

use super::{
    Call,
    context::{caller, dispatch, target, text, writable_thread},
    models,
    settings_of::Settings,
};
use crate::mcp::reply::{Failure, Outcome};

pub(super) const NAMES: &[&str] = &["ocean_thread_configure", "ocean_thread_group"];

fn configure(call: &Call<'_>, arguments: &Value) -> Outcome {
    let asked = &arguments["modelSelection"];
    if asked.is_null() {
        caller(call)?;
        let thread = target(call, arguments)?;
        return Ok(json!({
            "threadId": thread["id"],
            "modelSelection": thread["modelSelection"],
            "runtimeMode": thread["runtimeMode"],
            "interactionMode": thread["interactionMode"],
        }));
    }
    let thread = writable_thread(call, arguments)?;
    let selection = models::decoded(asked);
    let providers = models::providers(call);
    let held = if thread["modelSelection"]["instanceId"] == selection["instanceId"] {
        &thread["modelSelection"]["options"]
    } else {
        &Value::Null
    };
    models::refuse_agent_mode(
        text(&caller(call)?, "runtimeMode"),
        &selection["options"],
        selection["instanceId"]
            .as_str()
            .and_then(|instance| models::provider(&providers, instance)),
        held,
    )?;
    let kind = if thread["providerInstanceId"] == selection["instanceId"] {
        "thread.model-selection.set"
    } else {
        "provider.switch"
    };
    let known = selection["instanceId"]
        .as_str()
        .is_some_and(|instance| models::provider(&providers, instance).is_some());
    dispatch(
        call,
        json!({ "type": kind, "threadId": thread["id"], "modelSelection": selection }),
    )
    // Node names no reason for an instance it has no adapter for.
    .map_err(|failure| {
        if known {
            failure
        } else {
            Failure::failed("The operation could not be completed.")
        }
    })
}

fn group(call: &Call<'_>, arguments: &Value) -> Outcome {
    // The tool is hidden while the setting is off; a call that still arrives is
    // refused here too.
    if Settings::new(&call.state.settings.snapshot().settings).get("threadGroupsEnabled") != true {
        return Err(Failure::orchestrator(
            "capability_denied",
            "Thread groups is off on this machine. The user can turn it on in its Settings → Labs.",
        ));
    }
    let thread = writable_thread(call, arguments)?;
    let current = &thread["group"];
    let asked = &arguments["group"];
    let grouping = arguments["action"] == "group";
    if grouping && asked.is_null() {
        return Err(Failure::invalid("group requires `group` with an id and name."));
    }
    // Repeating a call, or renaming the thread's own group, is safe. Moving is
    // the person's call.
    if grouping && !current.is_null() && current["id"] != asked["id"] {
        return Err(Failure::invalid(format!(
            "Thread is already in the group \"{}\" ({}). Use ungroup first to move it.",
            text(current, "name"),
            text(current, "id"),
        )));
    }
    let chosen = if grouping {
        let mut chosen = asked.clone();
        if chosen["icon"].is_null()
            && current["id"] == asked["id"]
            && !current["icon"].is_null()
        {
            chosen["icon"] = current["icon"].clone();
        }
        chosen
    } else {
        Value::Null
    };
    let mut command = json!({
        "type": "thread.group.set",
        "threadId": thread["id"],
        "group": chosen,
    });
    if grouping {
        command["expectedGroup"] = current.clone();
    }
    dispatch(call, command)
}

pub(super) fn call(call: &Call<'_>, name: &str, arguments: &Value) -> Outcome {
    if name == "ocean_thread_configure" {
        configure(call, arguments)
    } else {
        group(call, arguments)
    }
}
