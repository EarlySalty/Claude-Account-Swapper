use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use serde_json::Value;

pub const HARNESS_INSTANCE: &str = "claudeAgent";
const EFFORTS: [&str; 4] = ["low", "medium", "high", "xhigh"];
const DEFAULT_EFFORT: &str = "high";
#[derive(Default)]
pub struct ModelNames {
    pub aliases: HashMap<String, String>,
    pub harness_prefixes: Vec<String>,
}

impl ModelNames {
    pub fn is_complete(&self) -> bool {
        self.aliases
            .iter()
            .flat_map(|(alias, full)| [alias, full])
            .chain(&self.harness_prefixes)
            .all(|name| !name.trim().is_empty())
    }

    fn resolve<'a>(&'a self, model: &'a str) -> &'a str {
        self.aliases.get(model).map_or(model, String::as_str)
    }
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

pub struct Pyramid<'a> {
    names: &'a ModelNames,
    value: Value,
    defaults: HashMap<String, String>,
}

impl<'a> Pyramid<'a> {
    pub fn read(path: &Path, defaults_path: Option<&Path>, names: &'a ModelNames) -> Result<Self> {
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
        Ok(Self {
            names,
            value,
            defaults,
        })
    }

    pub fn models(&self, role: &str) -> Option<Vec<String>> {
        let row = self.value.get("rollen")?.get(role)?;
        let list = row.get("modelle").unwrap_or(row).as_array()?;
        Some(
            list.iter()
                .filter_map(Value::as_str)
                .map(|model| self.names.resolve(model).to_owned())
                .collect(),
        )
    }

    pub fn runs_in_harness(&self, model: &str) -> bool {
        self.names
            .harness_prefixes
            .iter()
            .any(|prefix| model.starts_with(prefix))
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

    fn pyramid(json: &str, names: &'static ModelNames) -> Pyramid<'static> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pyramid.json");
        std::fs::write(&path, json).unwrap();
        Pyramid::read(&path, None, names).unwrap()
    }

    fn names() -> &'static ModelNames {
        Box::leak(Box::new(ModelNames {
            aliases: HashMap::from([("short".to_owned(), "claude-y".to_owned())]),
            harness_prefixes: vec!["gpt-h-".to_owned()],
        }))
    }

    #[test]
    fn roles_resolve_aliases_and_effort_follows_the_launcher_order() {
        let pyramid = pyramid(
            r#"{"version":1,"rollen":{"build":{"modelle":["short","claude-x"]}},
            "modell_effort":{"claude-x":"medium","claude-y":"low"},
            "rollen_effort":{"build":{"claude-x":"xhigh"}}}"#,
            names(),
        );
        assert_eq!(pyramid.models("build").unwrap(), ["claude-y", "claude-x"]);
        assert_eq!(pyramid.effort("build", "claude-x"), "xhigh");
        assert_eq!(pyramid.effort("other", "claude-x"), "medium");
        assert_eq!(pyramid.effort("build", "unlisted"), "high");
        assert_eq!(pyramid.effort("build", "claude-y"), "low");
        assert!(pyramid.runs_in_harness("gpt-h-1"));
        assert!(!pyramid.runs_in_harness("gpt-other"));
        assert!(pyramid.models("unknown").is_none());
    }

    #[test]
    fn role_hint_wins_over_model_hint() {
        let pyramid = pyramid(
            r#"{"version":1,"rollen":{},"modell_provider":{"m":"a"},
            "rollen_provider":{"build":{"m":"b"}}}"#,
            names(),
        );
        assert_eq!(pyramid.provider_hint("build", "m"), Some("b"));
        assert_eq!(pyramid.provider_hint("other", "m"), Some("a"));
    }

    #[test]
    fn a_file_without_version_or_roles_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pyramid.json");
        std::fs::write(&path, r#"{"rollen":{}}"#).unwrap();
        assert!(Pyramid::read(&path, None, names()).is_err());
    }

    #[test]
    fn a_blank_name_makes_the_model_names_incomplete() {
        assert!(ModelNames::default().is_complete());
        assert!(names().is_complete());
        let blank_prefix = ModelNames {
            harness_prefixes: vec![String::new()],
            ..ModelNames::default()
        };
        assert!(!blank_prefix.is_complete());
        let blank_target = ModelNames {
            aliases: HashMap::from([("short".to_owned(), " ".to_owned())]),
            ..ModelNames::default()
        };
        assert!(!blank_target.is_complete());
    }
}
