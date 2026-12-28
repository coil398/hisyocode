//! Model and reasoning selectors advertised by an ACP session.

use serde_json::{json, Value};

use crate::providers::model_catalog::{join_model_options, split_model_options, Model, ModelChoice, ModelOption};
use crate::session::PermissionMode;

use super::rpc::{RpcClient, RpcError};
use super::AgentError;

#[derive(Clone, Copy)]
pub(super) enum Selector {
    Model,
    Effort,
}

#[derive(Default)]
pub(super) struct SessionConfig {
    options: Vec<Value>,
    legacy_models: Value,
    legacy_modes: Value,
    /// Cursor。モデルの項目（context・fast・thinking）を別々に選ぶ。
    parameterized: bool,
}

impl SessionConfig {
    pub(super) fn new(parameterized: bool) -> Self {
        Self { parameterized, ..Self::default() }
    }

    pub(super) fn update(&mut self, response: &Value) {
        if let Some(options) = response.get("configOptions").and_then(Value::as_array) {
            self.options.clone_from(options);
        }
        if let Some(models) = response.get("models").filter(|models| models.is_object()) {
            self.legacy_models = models.clone();
        }
        if let Some(modes) = response.get("modes").filter(|modes| modes.is_object()) {
            self.legacy_modes = modes.clone();
        }
    }

    pub(super) fn permission_request(&self, session_id: &str, mode: &PermissionMode) -> Option<OptionRequest> {
        // Cursor の ask は編集もコマンドもできない読み取り専用。確認は agent のまま session/request_permission で受ける。
        if self.has_mode("agent") && self.has_mode("ask") {
            return self.mode_request(session_id, &["agent"], &[]);
        }
        let (primary, fallback): (&[&str], &[&str]) = match mode {
            PermissionMode::AutoReview => return None,
            PermissionMode::Supervised => (&["ask", "default", "supervised", "manual"], &[]),
            PermissionMode::AutoEdits => (&["accept-edits", "auto-edits"], &["ask", "default", "supervised", "manual"]),
            PermissionMode::Auto => (&["auto"], &["ask", "default", "supervised", "manual"]),
            PermissionMode::FullAccess => (&["bypass", "bypass-permissions", "full-access", "always-allow"], &["auto", "ask", "default", "supervised", "manual"]),
        };
        self.mode_request(session_id, primary, fallback)
    }

    pub(super) fn plan_mode_request(&self, session_id: &str) -> Option<OptionRequest> {
        self.mode_request(session_id, &["plan"], &[])
    }

    pub(super) fn supports_plan_mode(&self) -> bool {
        self.has_mode("plan")
    }

    fn has_mode(&self, wanted: &str) -> bool {
        self.mode_option().is_some_and(|option| choices(option).any(|(id, _, _)| id == wanted))
            || array(&self.legacy_modes["availableModes"]).any(|mode| mode["id"] == wanted)
    }

    pub(super) fn is_in_plan_mode(&self) -> bool {
        self.mode_option().is_some_and(|option| option["currentValue"] == "plan")
            || self.legacy_modes["currentModeId"] == "plan"
    }

    pub(super) fn current_work_mode(&self, session_id: &str) -> Option<OptionRequest> {
        if let Some(option) = self.mode_option() {
            if let Some(value) = option["currentValue"].as_str().filter(|id| *id != "plan") {
                return Some(OptionRequest {
                    method: "session/set_config_option",
                    params: json!({"sessionId": session_id, "configId": option["id"], "value": value}),
                });
            }
        }
        let value = self.legacy_modes["currentModeId"].as_str().filter(|id| *id != "plan")?;
        Some(OptionRequest {
            method: "session/set_mode",
            params: json!({"sessionId": session_id, "modeId": value}),
        })
    }

    fn mode_option(&self) -> Option<&Value> {
        self.options.iter().find(|option| {
            option["type"] == "select" && option["category"] == "mode" && option["id"].is_string()
        })
    }

    fn mode_request(&self, session_id: &str, primary: &[&str], fallback: &[&str]) -> Option<OptionRequest> {
        if let Some(option) = self.mode_option() {
            let ids: Vec<&str> = choices(option).map(|(id, _, _)| id).collect();
            if let Some(value) = pick_mode_id(&ids, primary, fallback) {
                return (option["currentValue"] != value).then(|| OptionRequest {
                    method: "session/set_config_option",
                    params: json!({"sessionId": session_id, "configId": option["id"], "value": value}),
                });
            }
        }
        let ids: Vec<&str> = array(&self.legacy_modes["availableModes"])
            .filter_map(|row| row["id"].as_str())
            .collect();
        let value = pick_mode_id(&ids, primary, fallback)?;
        (self.legacy_modes["currentModeId"] != value).then(|| OptionRequest {
            method: "session/set_mode",
            params: json!({"sessionId": session_id, "modeId": value}),
        })
    }

    fn select(&self, selector: Selector) -> Option<&Value> {
        let (category, names): (&str, &[&str]) = match selector {
            Selector::Model => ("model", &["model"]),
            Selector::Effort => (
                "thought_level",
                &[
                    "effort",
                    "reasoning",
                    "reasoning_effort",
                    "reasoning effort",
                    "thinking",
                    "thinking level",
                    "thought_level",
                ],
            ),
        };
        let mut selects = self.options.iter().filter(|option| {
            option["type"] == "select" && option["id"].as_str().is_some_and(|id| !id.is_empty())
                && !(self.parameterized && is_toggle(option))
        });
        selects
            .clone()
            .find(|option| option["category"] == category)
            .or_else(|| {
                selects.find(|option| {
                    [option["id"].as_str(), option["name"].as_str()]
                        .into_iter()
                        .flatten()
                        .any(|label| names.iter().any(|name| label.eq_ignore_ascii_case(name)))
                })
            })
    }

    fn model_select(&self) -> Option<&Value> {
        self.select(Selector::Model)
            .filter(|option| choices(option).next().is_some() || !self.legacy_models.is_object())
    }

    pub(super) fn current_model(&self) -> Option<&str> {
        self.model_select()
            .and_then(|option| option["currentValue"].as_str())
            .or_else(|| self.legacy_models["currentModelId"].as_str())
    }

    /// 項目の現在値を付けたモデル ID。
    pub(super) fn current_model_id(&self) -> Option<String> {
        Some(join_model_options(self.current_model()?, self.model_options().filter_map(|option| {
            Some((option["id"].as_str()?, option["currentValue"].as_str()?))
        })))
    }

    fn model_options(&self) -> impl Iterator<Item = &Value> {
        self.options.iter().filter(|option| {
            self.parameterized && option["type"] == "select" && option["id"].is_string()
                && (option["category"] == "model_config" || option["category"] == "thought_level" && is_toggle(option))
        })
    }

    /// 保存した ID を、このセッションが受ける ID と項目に分ける。
    pub(super) fn resolve_model<'a>(&self, id: &'a str) -> (String, Vec<(&'a str, &'a str)>) {
        let models = self.models();
        if !self.parameterized || models.iter().any(|model| model.id == id) {
            return (id.to_owned(), Vec::new());
        }
        let (base, options) = split_model_options(id);
        models.iter().find(|model| split_model_options(&model.id).0 == base)
            .map_or_else(|| (id.to_owned(), Vec::new()), |model| (model.id.clone(), options))
    }

    /// 選択中のモデルに無い項目や値は送らない。
    pub(super) fn model_option_request(&self, session_id: &str, id: &str, value: &str) -> Option<OptionRequest> {
        let option = self.options.iter().find(|option| option["id"] == id && option["category"] != "mode")?;
        (option["currentValue"] != value && choices(option).any(|(choice, _, _)| choice == value)).then(|| OptionRequest {
            method: "session/set_config_option",
            params: json!({"sessionId": session_id, "configId": id, "value": value}),
        })
    }

    /// `cursor/list_available_models` の応答。モデルを切り替えずに全モデルの項目が分かる。
    pub(super) fn listed_models(&self, response: &Value) -> Option<Vec<Model>> {
        let current = self.current_model();
        let models: Vec<Model> = array(&response["models"]).filter_map(|row| {
            let id = row["value"].as_str()?;
            let mut model = Model {
                id: id.into(),
                name: row["name"].as_str().unwrap_or(id).into(),
                is_default: current == Some(id),
                ..Model::default()
            };
            let mut config = Self::new(true);
            config.update(row);
            config.fill_effort(&mut model);
            Some(model)
        }).collect();
        (!models.is_empty()).then_some(models)
    }

    pub(super) fn current_effort(&self) -> Option<&str> {
        self.select(Selector::Effort)
            .and_then(|option| option["currentValue"].as_str())
    }

    pub(super) fn models(&self) -> Vec<Model> {
        let current = self.current_model();
        let model = |id: &str, name: &str, group: Option<&str>| Model {
            id: id.into(),
            name: name.into(),
            group: group.map(str::to_owned),
            is_default: current == Some(id),
            ..Model::default()
        };
        if let Some(option) = self.model_select() {
            choices(option)
                .map(|(value, name, group)| model(value, name, group))
                .collect()
        } else {
            array(&self.legacy_models["availableModels"])
                .filter_map(|row| {
                    let id = row["modelId"].as_str()?;
                    Some(model(id, row["name"].as_str().unwrap_or(id), None))
                })
                .collect()
        }
    }

    pub(super) fn fill_effort(&self, model: &mut Model) {
        if let Some(option) = self.select(Selector::Effort) {
            for (value, name, _) in choices(option) {
                model.efforts.push(value.to_owned());
                model
                    .effort_labels
                    .insert(value.to_owned(), name.to_owned());
            }
            model.default_effort = option["currentValue"]
                .as_str()
                .filter(|value| model.effort_labels.contains_key(*value))
                .map(str::to_owned);
        }
        model.options = self.model_options().map(|option| {
            let id = option["id"].as_str().unwrap_or_default();
            ModelOption {
                id: id.into(),
                name: option["name"].as_str().unwrap_or(id).into(),
                choices: choices(option).map(|(value, name, _)| ModelChoice {
                    value: value.into(),
                    name: name.trim_matches('\u{200b}').into(),
                }).collect(),
                default: option["currentValue"].as_str().map(str::to_owned),
            }
        }).collect();
    }

    pub(super) fn request(
        &self,
        session_id: &str,
        selector: Selector,
        value: &str,
    ) -> Result<Option<OptionRequest>, AgentError> {
        let option = match selector {
            Selector::Model => self.model_select(),
            Selector::Effort => self.select(selector),
        };
        if let Some(option) = option {
            if option["currentValue"] == value {
                return Ok(None);
            }
            if choices(option).any(|(id, _, _)| id == value) {
                return Ok(Some(OptionRequest {
                    method: "session/set_config_option",
                    params: json!({ "sessionId": session_id, "configId": option["id"], "value": value }),
                }));
            }
        } else if matches!(selector, Selector::Model) {
            if self.current_model() == Some(value) {
                return Ok(None);
            }
            if array(&self.legacy_models["availableModels"]).any(|model| model["modelId"] == value)
            {
                return Ok(Some(OptionRequest {
                    method: "session/set_model",
                    params: json!({ "sessionId": session_id, "modelId": value }),
                }));
            }
        }
        let label = match selector {
            Selector::Model => "モデル",
            Selector::Effort => "思考量",
        };
        Err(AgentError::Rejected {
            message: format!("{label}「{value}」はこのセッションで選べません"),
        })
    }

    pub(super) fn apply(&mut self, request: &OptionRequest, response: &Value) {
        self.update(response);
        if request.method == "session/set_config_option" && response["configOptions"].is_null() {
            if let Some(option) = self.options.iter_mut().find(|option| option["id"] == request.params["configId"]) {
                option["currentValue"] = request.params["value"].clone();
            }
        }
        if request.method == "session/set_model" && response["models"].is_null() {
            self.legacy_models["currentModelId"] = request.params["modelId"].clone();
        }
        if request.method == "session/set_mode" && response["modes"].is_null() {
            self.legacy_modes["currentModeId"] = request.params["modeId"].clone();
        }
    }
}

#[derive(Clone)]
pub(super) struct OptionRequest {
    pub(super) method: &'static str,
    pub(super) params: Value,
}

impl OptionRequest {
    pub(super) fn send(
        &self,
        rpc: &RpcClient,
        timeout: std::time::Duration,
    ) -> Result<Value, RpcError> {
        rpc.request(self.method, self.params.clone(), timeout)
    }
}

fn pick_mode_id<'a>(ids: &[&'a str], primary: &[&str], fallback: &[&str]) -> Option<&'a str> {
    let matches = |id: &str, name: &str| {
        let normalized: String = id.chars().filter(char::is_ascii_alphanumeric).collect();
        normalized.eq_ignore_ascii_case(&name.replace('-', ""))
    };
    primary
        .iter()
        .chain(fallback.iter())
        .find_map(|wanted| ids.iter().copied().find(|id| matches(id, wanted)))
}

fn array(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

fn is_toggle(option: &Value) -> bool {
    choices(option).next().is_some() && choices(option).all(|(value, _, _)| matches!(value, "true" | "false"))
}

fn choices(option: &Value) -> impl Iterator<Item = (&str, &str, Option<&str>)> {
    array(&option["options"]).flat_map(|row| {
        let group = row["group"].as_str().and_then(|_| row["name"].as_str());
        let entries = row["options"]
            .as_array()
            .map_or_else(|| std::slice::from_ref(row), Vec::as_slice);
        entries.iter().filter_map(move |entry| {
            let value = entry["value"].as_str()?;
            Some((value, entry["name"].as_str().unwrap_or(value), group))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(name: &str) -> SessionConfig {
        let wire = match name {
            "devin" => include_str!("../../tests/fixtures/acp/devin-session-new.json"),
            "opencode" => include_str!("../../tests/fixtures/acp/opencode-session-new.json"),
            _ => unreachable!(),
        };
        let mut config = SessionConfig::default();
        config.update(&serde_json::from_str(wire).unwrap());
        config
    }

    #[test]
    fn installed_devin_reports_current_model_but_no_selectable_models() {
        let config = sample("devin");
        assert_eq!(config.current_model(), Some("swe-1-6-fast"));
        assert!(config.models().is_empty());
    }

    #[test]
    fn installed_opencode_preserves_model_ids_effort_labels_and_default() {
        let config = sample("opencode");
        let mut models = config.models();
        assert_eq!(models[0].id, "anthropic/claude-fable-5");
        let current = models.iter_mut().find(|model| model.is_default).unwrap();
        assert_eq!(Some(current.id.as_str()), config.current_model());
        config.fill_effort(current);
        assert_eq!(
            current.efforts,
            ["low", "medium", "high", "xhigh", "max", "default"]
        );
        assert_eq!(current.effort_label("xhigh"), "最高");
        assert_eq!(current.default_effort.as_deref(), Some("default"));
    }

    #[test]
    fn model_and_effort_requests_use_advertised_ids_and_values() {
        let mut config = SessionConfig::default();
        config.update(&json!({
            "models": {
                "currentModelId": "legacy-a",
                "availableModels": [
                    { "modelId": "legacy-a", "name": "Model A" },
                    { "modelId": "legacy-b", "name": "Model B (High)" }
                ]
            }
        }));
        assert_eq!(config.models()[1].name, "Model B (High)");
        let request = config
            .request("sess", Selector::Model, "legacy-b")
            .unwrap()
            .unwrap();
        assert_eq!(request.method, "session/set_model");
        assert_eq!(
            request.params,
            json!({"sessionId": "sess", "modelId": "legacy-b"})
        );
        config.apply(&request, &Value::Null);
        assert_eq!(config.current_model(), Some("legacy-b"));

        config.update(&json!({"configOptions": [{
            "id": "model-selector", "category": "model", "type": "select",
            "currentValue": "runtime/a",
            "options": [{
                "group": "runtime", "name": "Runtime models",
                "options": [
                    {"value": "runtime/a", "name": "Model A"},
                    {"value": "runtime/b", "name": "Model B"}
                ]
            }]
        }, {
            "id": "reasoning-budget", "category": "thought_level", "type": "select",
            "currentValue": "budget=100",
            "options": [
                {"value": "budget=100", "name": "Short"},
                {"value": "budget=300", "name": "Deep"}
            ]
        }]}));
        assert_eq!(config.models()[1].group.as_deref(), Some("Runtime models"));
        let model = config
            .request("sess", Selector::Model, "runtime/b")
            .unwrap()
            .unwrap();
        let effort = config
            .request("sess", Selector::Effort, "budget=300")
            .unwrap()
            .unwrap();
        assert_eq!(model.method, "session/set_config_option");
        assert_eq!(
            model.params,
            json!({"sessionId": "sess", "configId": "model-selector", "value": "runtime/b"})
        );
        assert_eq!(effort.method, "session/set_config_option");
        assert_eq!(
            effort.params,
            json!({"sessionId": "sess", "configId": "reasoning-budget", "value": "budget=300"})
        );
        assert!(config.request("sess", Selector::Effort, "high").is_err());
    }

    #[test]
    fn plan_mode_detects_config_and_legacy_options() {
        let mut config = SessionConfig::default();
        assert!(!config.supports_plan_mode());
        assert!(config.plan_mode_request("sess").is_none());

        config.update(&json!({"modes": {"currentModeId":"default", "availableModes":[{"id":"default"}, {"id":"plan"}]}}));
        let request = config.plan_mode_request("sess").unwrap();
        assert_eq!(request.method, "session/set_mode");
        assert_eq!(request.params, json!({"sessionId":"sess","modeId":"plan"}));
        config.apply(&request, &json!({}));
        assert!(config.supports_plan_mode());
        assert!(config.plan_mode_request("sess").is_none());

        config.update(&json!({"configOptions":[{"id":"mode","category":"mode","type":"select",
            "currentValue":"default","options":[{"value":"default","name":"Default"},{"value":"plan","name":"Plan"}]
        }]}));
        let request = config.plan_mode_request("sess").unwrap();
        assert_eq!(request.method, "session/set_config_option");
        assert_eq!(request.params, json!({"sessionId":"sess","configId":"mode","value":"plan"}));
    }

    #[test]
    fn cursor_permissions_never_select_the_read_only_ask_mode() {
        let modes = ["agent", "plan", "ask"];
        let all = [PermissionMode::Supervised, PermissionMode::AutoEdits, PermissionMode::Auto, PermissionMode::FullAccess];
        for current in modes {
            let mut legacy = SessionConfig::default();
            legacy.update(&json!({"modes": {"currentModeId": current,
                "availableModes": modes.map(|id| json!({"id": id}))}}));
            let mut config = SessionConfig::default();
            config.update(&json!({"configOptions": [{"id": "mode", "category": "mode", "type": "select",
                "currentValue": current, "options": modes.map(|id| json!({"value": id, "name": id}))}]}));
            for mode in &all {
                let legacy = legacy.permission_request("sess", mode);
                let config = config.permission_request("sess", mode);
                if current == "agent" {
                    assert!(legacy.is_none() && config.is_none());
                } else {
                    assert_eq!(legacy.unwrap().params["modeId"], "agent");
                    assert_eq!(config.unwrap().params["value"], "agent");
                }
            }
        }
    }

    fn cursor_options() -> Value {
        json!([
            {"id": "thinking", "name": "Thinking", "category": "thought_level", "type": "select", "currentValue": "true",
             "options": [{"value": "false", "name": "Off"}, {"value": "true", "name": "On"}]},
            {"id": "context", "name": "Context", "category": "model_config", "type": "select", "currentValue": "300k",
             "options": [{"value": "300k", "name": "300K"}, {"value": "1m", "name": "1M"}]},
            {"id": "reasoning", "name": "Reasoning", "category": "thought_level", "type": "select", "currentValue": "high",
             "options": [{"value": "low", "name": "Low"}, {"value": "high", "name": "High"}]},
            {"id": "fast", "name": "Fast", "category": "model_config", "type": "select", "currentValue": "false",
             "options": [{"value": "false", "name": "Off"}, {"value": "true", "name": "Fast\u{200b}\u{200b}"}]}
        ])
    }

    #[test]
    fn cursor_model_list_separates_effort_from_the_other_options() {
        let mut config = SessionConfig::new(true);
        config.update(&json!({"models": {"currentModelId": "opus", "availableModels": [{"modelId": "opus"}]}}));
        let models = config.listed_models(&json!({"models": [
            {"value": "default", "name": "Auto", "configOptions": []},
            {"value": "opus", "name": "Opus", "configOptions": cursor_options()},
        ]})).unwrap();
        assert!(models[0].efforts.is_empty() && models[0].options.is_empty() && !models[0].is_default);
        assert!(models[1].is_default);
        assert_eq!(models[1].efforts, ["low", "high"]);
        assert_eq!(models[1].default_effort.as_deref(), Some("high"));
        let ids: Vec<_> = models[1].options.iter().map(|option| option.id.as_str()).collect();
        assert_eq!(ids, ["thinking", "context", "fast"]);
        assert_eq!(models[1].options[2].choices[1].name, "Fast");
        assert_eq!(models[1].id_with_options(None, Some(("context", "1m"))), "opus[thinking=true,context=1m,fast=false]");
        assert!(config.listed_models(&json!({"models": []})).is_none());
    }

    #[test]
    fn cursor_model_ids_resolve_across_plain_and_parameterized_catalogs() {
        let catalog = |id: &str| {
            let mut config = SessionConfig::new(true);
            config.update(&json!({"models": {"currentModelId": id, "availableModels": [{"modelId": id}]}}));
            config
        };
        let mut plain = catalog("grok-4.7");
        assert_eq!(plain.resolve_model("grok-4.7[context=256k,fast=true]"),
            ("grok-4.7".into(), vec![("context", "256k"), ("fast", "true")]));
        assert_eq!(catalog("grok-4.7[fast=true]").resolve_model("grok-4.7").0, "grok-4.7[fast=true]");
        assert_eq!(plain.resolve_model("gone[fast=true]").0, "gone[fast=true]");

        plain.update(&json!({"configOptions": cursor_options()}));
        assert_eq!(plain.current_model_id().as_deref(), Some("grok-4.7[thinking=true,context=300k,fast=false]"));
        assert_eq!(plain.model_option_request("s", "fast", "true").unwrap().params,
            json!({"sessionId": "s", "configId": "fast", "value": "true"}));
        assert!(plain.model_option_request("s", "fast", "false").is_none());
        assert!(plain.model_option_request("s", "context", "500k").is_none());
        assert!(plain.model_option_request("s", "missing", "true").is_none());
    }

    #[test]
    fn agy_modes_map_auto_and_full_access_to_auto_mode() {
        let mut config = SessionConfig::default();
        config.update(&json!({
            "configOptions": [{
                "id": "mode",
                "category": "mode",
                "type": "select",
                "currentValue": "default",
                "options": [
                    { "value": "default", "name": "Default" },
                    { "value": "accept-edits", "name": "Accept edits" },
                    { "value": "auto", "name": "Auto" },
                    { "value": "plan", "name": "Plan" }
                ]
            }]
        }));
        assert!(config.permission_request("sess", &PermissionMode::Supervised).is_none());
        let edits = config.permission_request("sess", &PermissionMode::AutoEdits).unwrap();
        assert_eq!(edits.method, "session/set_config_option");
        assert_eq!(edits.params["value"], "accept-edits");

        let auto = config.permission_request("sess", &PermissionMode::Auto).unwrap();
        assert_eq!(auto.method, "session/set_config_option");
        assert_eq!(auto.params["value"], "auto");

        let full = config.permission_request("sess", &PermissionMode::FullAccess).unwrap();
        assert_eq!(full.method, "session/set_config_option");
        assert_eq!(full.params["value"], "auto");

        config.apply(&full, &json!({
            "configOptions": [{
                "id": "mode",
                "category": "mode",
                "type": "select",
                "currentValue": "auto",
                "options": [
                    { "value": "default", "name": "Default" },
                    { "value": "accept-edits", "name": "Accept edits" },
                    { "value": "auto", "name": "Auto" },
                    { "value": "plan", "name": "Plan" }
                ]
            }]
        }));
        let back = config.permission_request("sess", &PermissionMode::Supervised).unwrap();
        assert_eq!(back.method, "session/set_config_option");
        assert_eq!(back.params["value"], "default");
    }
}
