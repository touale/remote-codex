use super::execution_policy;
use remote_codex_core::session::SessionBinding;
use remote_codex_protocol::Fault;
use serde_json::{Value, json};
use std::path::Path;

#[cfg(test)]
#[path = "settings_tests.rs"]
mod tests;

pub(crate) fn restore(
    snapshot: &Value,
    binding: &SessionBinding,
    full_access: bool,
) -> Result<Value, Fault> {
    let mut params = json!({"threadId":binding.session.id});
    for key in [
        "model",
        "effort",
        "summary",
        "serviceTier",
        "personality",
        "collaborationMode",
        "disabledPluginIds",
        "approvalPolicy",
        "approvalsReviewer",
    ] {
        if let Some(value) = snapshot
            .get(key)
            .filter(|v| !v.is_null() || key == "serviceTier")
        {
            params[key] = value.clone();
        }
    }
    let policy = &snapshot["sandboxPolicy"];
    match policy["type"].as_str() {
        Some("dangerFullAccess") if full_access => {
            params["permissions"] = json!(":danger-full-access")
        }
        Some("readOnly" | "workspaceWrite") => params["sandboxPolicy"] = policy.clone(),
        _ => {
            return Err(Fault::new(
                "SETTINGS_UNCONFIRMED",
                "execution permissions were not confirmed before interruption; review the session settings before continuing",
            ));
        }
    }
    prepare_thread("thread/settings/update", &params, binding)?;
    Ok(params)
}

/// Native preferences may change while the environment's authority stays fixed.
pub(crate) fn prepare_thread(
    method: &str,
    params: &Value,
    binding: &SessionBinding,
) -> Result<(), Fault> {
    let running = method == "turn/settings/update";
    let fields = if running {
        &[
            "threadId",
            "turnId",
            "model",
            "effort",
            "summary",
            "serviceTier",
            "approvalsReviewer",
            "environments",
        ][..]
    } else {
        &[
            "threadId",
            "model",
            "effort",
            "summary",
            "serviceTier",
            "personality",
            "collaborationMode",
            "multiAgentMode",
            "disabledPluginIds",
            "cwd",
            "permissions",
            "sandboxPolicy",
            "approvalPolicy",
            "approvalsReviewer",
            "environments",
        ][..]
    };
    known_fields(params, fields)?;
    // Native frontends can serialize an unset environment selection as null.
    if !params["environments"].is_null() {
        return Err(invalid());
    }
    if params["threadId"].as_str() != Some(&binding.session.id) {
        return Err(Fault::new(
            "SESSION_MISMATCH",
            "settings belong to another session",
        ));
    }
    // This method is a user preference action from the private native frontend.
    // Execution is authorized separately after native confirmation succeeds.
    let full = params["permissions"] == ":danger-full-access"
        || params
            .pointer("/sandboxPolicy/type")
            .and_then(Value::as_str)
            == Some("dangerFullAccess");
    execution_policy::validate(params, binding, full)
}

/// Persist native preferences only in the local Codex user configuration.
/// Validate the complete batch before forwarding any write to native Codex.
pub(crate) fn prepare_config(
    method: &str,
    params: &mut Value,
    binding: &SessionBinding,
) -> Result<(), Fault> {
    let batch = method == "config/batchWrite";
    known_fields(
        params,
        if batch {
            &["edits", "filePath", "expectedVersion", "reloadUserConfig"]
        } else {
            &[
                "keyPath",
                "value",
                "mergeStrategy",
                "filePath",
                "expectedVersion",
            ]
        },
    )?;
    let target = Path::new(&binding.codex_home).join("config.toml");
    if let Some(path) = params.get("filePath").filter(|value| !value.is_null()) {
        let path = path.as_str().ok_or_else(invalid)?;
        if Path::new(path) != target
            && target.canonicalize().ok().as_deref() != Some(Path::new(path))
        {
            return Err(Fault::new(
                "CONFIG_TARGET_MISMATCH",
                "defaults must be saved to this computer's Codex user config",
            ));
        }
    }
    if let Some(version) = params.get("expectedVersion")
        && !version.is_null()
        && !version.is_string()
    {
        return Err(invalid());
    }
    if batch {
        if params
            .get("reloadUserConfig")
            .is_some_and(|value| !value.is_boolean())
        {
            return Err(invalid());
        }
        let edits = params["edits"].as_array().ok_or_else(invalid)?;
        if edits.is_empty() || edits.len() > 64 {
            return Err(invalid());
        }
        for edit in edits {
            known_fields(edit, &["keyPath", "value", "mergeStrategy"])?;
            validate_edit(edit, &binding.session.cwd)?;
        }
    } else {
        validate_edit(params, &binding.session.cwd)?;
    }
    params["filePath"] = json!(target.to_str().ok_or_else(invalid)?);
    if batch {
        // Apply live preferences through thread/turn settings; saving a default
        // must not reload unrelated permission or execution configuration.
        params["reloadUserConfig"] = json!(false);
    }
    Ok(())
}

fn validate_edit(edit: &Value, cwd: &str) -> Result<(), Fault> {
    let key = edit["keyPath"].as_str().ok_or_else(invalid)?;
    // Match the complete quoted path, never a projects.* prefix: a bound TUI
    // can record the user's trust choice only for its own remote workspace.
    let project_trust = key == format!("projects.{}.trust_level", json!(cwd));
    if !preference_key(key) && !project_trust {
        return Err(Fault::new(
            "UNSUPPORTED_CONFIG_SETTING",
            "this workspace can save native preferences and its own project trust; the execution ceiling is managed by remote-codex config -n NAME",
        ));
    }
    let value = edit.get("value").ok_or_else(invalid)?;
    let valid_value = value.is_null()
        || if key.rsplit('.').next() == Some("daybreak") {
            value.is_boolean()
        } else {
            value.is_string()
        };
    if !matches!(edit["mergeStrategy"].as_str(), Some("replace" | "upsert")) || !valid_value {
        return Err(invalid());
    }
    if project_trust && !matches!(value.as_str(), Some("trusted" | "untrusted")) {
        return Err(invalid());
    }
    if key.rsplit('.').next() == Some("approvals_reviewer") {
        execution_policy::validate_reviewer(value)?;
    }
    Ok(())
}

fn preference_key(key: &str) -> bool {
    const KEYS: &[&str] = &[
        "model",
        "daybreak",
        "model_reasoning_effort",
        "model_reasoning_summary",
        "model_verbosity",
        "plan_mode_reasoning_effort",
        "service_tier",
        "personality",
        "review_model",
        "approvals_reviewer",
    ];
    if KEYS.contains(&key) {
        return true;
    }
    let Some((profile, key)) = key
        .strip_prefix("profiles.")
        .and_then(|key| key.split_once('.'))
    else {
        return false;
    };
    !profile.is_empty()
        && profile
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-".contains(&byte))
        && KEYS.contains(&key)
}

pub(super) fn known_fields(value: &Value, allowed: &[&str]) -> Result<(), Fault> {
    let object = value.as_object().ok_or_else(invalid)?;
    if object.keys().any(|key| !allowed.contains(&key.as_str())) {
        return Err(invalid());
    }
    Ok(())
}

fn invalid() -> Fault {
    Fault::new(
        "INVALID_NATIVE_SETTINGS",
        "unsupported or invalid native settings parameters",
    )
}
