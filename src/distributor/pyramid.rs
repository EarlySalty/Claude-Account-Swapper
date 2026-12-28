use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde_json::Value;

pub const HARNESS_INSTANCE: &str = "claudeAgent";
const HARNESS_PREFIXES: [&str; 2] = ["gpt-6-", "gpt-6."];
const EFFORTS: [&str; 4] = ["low", "medium", "high", "xhigh"];
const DEFAULT_EFFORT: &str = "high";
const ALIASES: [(&str, &str); 10] = [
    ("astra", "gpt-6-astra"),
    ("luna", "gpt-6-luna"),
    ("sol", "gpt-6.1-sol"),
    ("opus55", "claude-opus-5-5"),
    ("grok", "grok-4.6"),
    ("glm", "glm-5.3-flash"),
    ("glm-token", "glm-5.3-flash-token"),
    ("glm53", "glm-5.3"),
    ("glm-x", "glm-5.3-flash-x"),
    ("fable", "claude-fable-5-1"),
];

pub fn resolve_alias(model: &str) -> &str {
    ALIASES
        .iter()
        .find(|(alias, _)| *alias == model)
        .map_or(model, |(_, full)| full)
}

pub fn default_driver(model: &str) -> &'static str {
    if model.starts_with("gpt-") {
        "codex"
    } else if model.starts_with("claude-") {
        "claudeAgent"
    } else if model.starts_with("gemini-") {
        "antigravity"
    } else {
        "grok"
    }
}

pub fn runs_in_harness(model: &str) -> bool {
    HARNESS_PREFIXES
        .iter()
        .any(|prefix| model.starts_with(prefix))
}

pub struct Pyramid {
    value: Value,
    defaults: HashMap<String, String>,
}

impl Pyramid {
    pub fn read(path: &Path, defaults_path: Option<&Path>) -> Result<Self> {
        let text = std::fs::read_to_string(path).context("pyramid file is not readable")?;
        let value: Value = serde_json::from_str(&text).context("pyramid file is not valid JSON")?;
        ensure!(
            value.get("version").and_then(Value::as_u64) == Some(1),
            "pyramid file needs version 1"
        );
        ensure!(
            value.get("rollen").is_some_and(Value::is_object),
            "pyramid file has no roles"
        );
        let defaults = match defaults_path {
            Some(path) => {
                let text = std::fs::read_to_string(path).context("effort defaults not readable")?;
                serde_json::from_str(&text).context("effort defaults are not valid JSON")?
            }
            None => HashMap::new(),
        };
        Ok(Self { value, defaults })
    }

    pub fn models(&self, role: &str) -> Option<Vec<String>> {
        let row = self.value.get("rollen")?.get(role)?;
        let list = row.get("modelle").unwrap_or(row).as_array()?;
        Some(
            list.iter()
                .filter_map(Value::as_str)
                .map(|model| resolve_alias(model).to_owned())
                .collect(),
        )
    }

    pub fn provider_hint(&self, role: &str, model: &str) -> Option<&str> {
        fn hint(value: Option<&Value>) -> Option<&str> {
            value
                .and_then(Value::as_str)
                .filter(|hint| !hint.is_empty())
        }
        hint(
            self.value
                .get("rollen_provider")
                .and_then(|roles| roles.get(role))
                .and_then(|models| models.get(model)),
        )
        .or_else(|| {
            hint(
                self.value
                    .get("modell_provider")
                    .and_then(|models| models.get(model)),
            )
        })
    }

    pub fn effort(&self, role: &str, model: &str) -> String {
        fn valid(value: Option<&str>) -> Option<&str> {
            value.filter(|effort| EFFORTS.contains(effort))
        }
        let by_role = self
            .value
            .get("rollen_effort")
            .and_then(|roles| roles.get(role));
        [by_role, self.value.get("modell_effort")]
            .into_iter()
            .find_map(|section| valid(section?.get(model)?.as_str()))
            .or_else(|| valid(self.defaults.get(model).map(String::as_str)))
            .unwrap_or(DEFAULT_EFFORT)
            .to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pyramid(json: &str) -> Pyramid {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pyramid.json");
        std::fs::write(&path, json).unwrap();
        Pyramid::read(&path, None).unwrap()
    }

    #[test]
    fn roles_resolve_aliases_and_effort_follows_the_launcher_order() {
        let pyramid = pyramid(
            r#"{"version":1,"rollen":{"build":{"modelle":["sol","claude-x"]}},
            "modell_effort":{"claude-x":"medium","gpt-6.1-sol":"low"},
            "rollen_effort":{"build":{"claude-x":"xhigh"}}}"#,
        );
        assert_eq!(
            pyramid.models("build").unwrap(),
            ["gpt-6.1-sol", "claude-x"]
        );
        assert_eq!(pyramid.effort("build", "claude-x"), "xhigh");
        assert_eq!(pyramid.effort("other", "claude-x"), "medium");
        assert_eq!(pyramid.effort("build", "unlisted"), "high");
        assert!(pyramid.models("unknown").is_none());
    }

    #[test]
    fn role_hint_wins_over_model_hint() {
        let pyramid = pyramid(
            r#"{"version":1,"rollen":{},"modell_provider":{"m":"a"},
            "rollen_provider":{"build":{"m":"b"}}}"#,
        );
        assert_eq!(pyramid.provider_hint("build", "m"), Some("b"));
        assert_eq!(pyramid.provider_hint("other", "m"), Some("a"));
    }

    #[test]
    fn a_file_without_version_or_roles_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pyramid.json");
        std::fs::write(&path, r#"{"rollen":{}}"#).unwrap();
        assert!(Pyramid::read(&path, None).is_err());
    }
}
