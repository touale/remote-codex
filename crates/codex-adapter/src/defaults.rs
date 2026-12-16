//! Native configuration preview without starting a thread or opening an environment.
use crate::engine::Engine;
use remote_codex_core::desktop::{ConfirmedSettings, ModelOption, SessionDefaults};
use remote_codex_protocol::Fault;
use serde_json::{Value, json};
use std::time::Duration;

pub(crate) struct Catalog {
    pub models: Vec<ModelOption>,
    default_model: Option<String>,
}
pub(crate) async fn read(engine: &Engine, mode: &str) -> Result<SessionDefaults, Fault> {
    let (config, catalog) = tokio::try_join!(
        engine.call("config/read", json!({"includeLayers":false})),
        catalog(engine, None)
    )?;
    resolve(&config["config"], catalog, mode)
}
fn resolve(config: &Value, catalog: Catalog, mode: &str) -> Result<SessionDefaults, Fault> {
    let model = config["model"]
        .as_str()
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
        .or(catalog.default_model)
        .ok_or_else(|| {
            Fault::new(
                "NATIVE_DEFAULTS_UNAVAILABLE",
                "Codex did not report a default model.",
            )
        })?;
    let effort = config["model_reasoning_effort"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| {
            catalog
                .models
                .iter()
                .find(|m| m.id == model)
                .map(|m| m.default_effort.clone())
                .filter(|v| !v.is_empty())
        });
    Ok(SessionDefaults {
        settings: ConfirmedSettings {
            mode: remote_codex_core::goals::CollaborationMode::Agent,
            model,
            effort,
            service_tier: config["service_tier"].as_str().map(str::to_owned),
            full_access: crate::thread::binding::full_access(mode),
            // New threads start on-request, regardless of their execution ceiling.
            approval_policy: crate::thread::binding::START_APPROVAL_POLICY.into(),
            reviewer: config["approvals_reviewer"]
                .as_str()
                .unwrap_or("user")
                .into(),
        },
        models: catalog.models,
    })
}
pub(crate) async fn catalog(engine: &Engine, thread: Option<&str>) -> Result<Catalog, Fault> {
    let (catalog, enabled) = tokio::join!(read_catalog(engine), fast_enabled(engine, thread));
    let mut catalog = catalog?;
    if !enabled {
        for model in &mut catalog.models {
            model.fast_tier = None;
        }
    }
    Ok(catalog)
}

async fn fast_enabled(engine: &Engine, thread: Option<&str>) -> bool {
    // Older native versions may omit this capability. A missing reply must not block model selection.
    let params = thread.map_or_else(|| json!({}), |id| json!({"threadId":id}));
    match tokio::time::timeout(
        Duration::from_secs(3),
        engine.call("experimentalFeature/list", params),
    )
    .await
    {
        Ok(Ok(value)) => value["data"].as_array().is_some_and(|features| {
            features
                .iter()
                .any(|feature| feature["name"] == "fast_mode" && feature["enabled"] == true)
        }),
        _ => false,
    }
}

async fn read_catalog(engine: &Engine) -> Result<Catalog, Fault> {
    let mut result = Vec::new();
    let mut default_model = None;
    let mut cursor = None;
    for _ in 0..10 {
        let value = engine
            .call("model/list", json!({"cursor":cursor,"limit":100}))
            .await?;
        for model in value["data"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|m| m["hidden"] != true)
        {
            if model["isDefault"] == true {
                default_model = model["model"].as_str().map(str::to_owned);
            }
            result.push(ModelOption {
                id: text(model, "model"),
                name: text(model, "displayName"),
                description: text(model, "description"),
                default_effort: text(model, "defaultReasoningEffort"),
                fast_tier: fast_tier(model).map(str::to_owned),
                efforts: model["supportedReasoningEfforts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|e| e["reasoningEffort"].as_str().map(str::to_owned))
                    .collect(),
            });
        }
        cursor = value["nextCursor"].as_str().map(str::to_owned);
        if cursor.is_none() {
            return Ok(Catalog {
                models: result,
                default_model,
            });
        }
    }
    Err(Fault::new(
        "NATIVE_CATALOG_LIMIT",
        "Model catalog exceeded its page limit.",
    ))
}

fn fast_tier(model: &Value) -> Option<&str> {
    if let Some(tiers) = model.get("serviceTiers") {
        return tiers
            .as_array()?
            .iter()
            .filter(|tier| {
                tier["name"]
                    .as_str()
                    .is_some_and(|name| name.eq_ignore_ascii_case("fast"))
            })
            .find_map(|tier| tier["id"].as_str().filter(|id| !id.is_empty()));
    }
    model["additionalSpeedTiers"]
        .as_array()?
        .iter()
        .any(|tier| tier == "fast")
        .then_some("priority")
}

fn text(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or_default().into()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn catalog() -> Catalog {
        Catalog {
            default_model: Some("native-default".into()),
            models: vec![ModelOption {
                id: "native-default".into(),
                name: "Native".into(),
                description: String::new(),
                efforts: vec!["medium".into()],
                default_effort: "medium".into(),
                fast_tier: None,
            }],
        }
    }
    #[test]
    fn native_defaults_and_server_policy_are_independent() -> Result<(), Fault> {
        let value = resolve(
            &json!({"sandbox_mode":"danger-full-access"}),
            catalog(),
            "sandboxed",
        )?;
        assert_eq!(value.settings.model, "native-default");
        assert_eq!(value.settings.effort.as_deref(), Some("medium"));
        assert_eq!(value.settings.reviewer, "user");
        assert!(!value.settings.full_access);
        assert_eq!(value.settings.approval_policy, "on-request");
        let value = resolve(
            &json!({"model":"custom", "model_reasoning_effort":"high", "approvals_reviewer":"auto_review", "service_tier":"fast"}),
            catalog(),
            "unrestricted",
        )?;
        assert_eq!(value.settings.model, "custom");
        assert_eq!(value.settings.effort.as_deref(), Some("high"));
        assert_eq!(value.settings.service_tier.as_deref(), Some("fast"));
        assert_eq!(value.settings.reviewer, "auto_review");
        assert!(value.settings.full_access);
        assert_eq!(value.settings.approval_policy, "on-request");
        Ok(())
    }
    #[test]
    fn fast_uses_the_advertised_tier_and_respects_an_empty_catalog() {
        assert_eq!(
            fast_tier(&json!({"serviceTiers":[{"id":"speed-id","name":"Fast"}]})),
            Some("speed-id")
        );
        assert_eq!(
            fast_tier(&json!({"additionalSpeedTiers":["fast"]})),
            Some("priority")
        );
        assert_eq!(
            fast_tier(&json!({"serviceTiers":[],"additionalSpeedTiers":["fast"]})),
            None
        );
    }
    #[test]
    fn missing_native_default_is_an_error_not_first_catalog_entry() {
        let mut models = catalog();
        models.default_model = None;
        assert_eq!(
            resolve(&json!({}), models, "sandboxed")
                .err()
                .map(|error| error.code),
            Some("NATIVE_DEFAULTS_UNAVAILABLE".into())
        );
    }
}
