//! What the prompt box offers, and checks on what it sends back.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
    time::SystemTime,
};

use protocol::{ModelOption, PromptOptions, RunOptions};
use serde_json::Value;

use crate::state::lock;

/// Aliases for the latest model of each kind.
const MODELS: [(&str, &str); 4] = [
    ("fable", "Fable"),
    ("opus", "Opus"),
    ("sonnet", "Sonnet"),
    ("haiku", "Haiku"),
];
const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
const MAX_MODEL: usize = 100;

/// Both end up as arguments of the CLI, so neither may look like an option.
pub fn check(options: &RunOptions) -> Result<(), String> {
    if options.model.as_deref().is_some_and(|m| !is_model(m)) {
        return Err("That is not a valid model name".into());
    }
    if options.effort.as_deref().is_some_and(|e| !is_effort(e)) {
        return Err(format!("The effort must be one of {}", EFFORTS.join(", ")));
    }
    Ok(())
}

fn is_model(name: &str) -> bool {
    (1..=MAX_MODEL).contains(&name.len())
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:/@[]-".contains(&b))
}

fn is_effort(name: &str) -> bool {
    EFFORTS.contains(&name)
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Defaults {
    mode: Option<String>,
    model: Option<String>,
    effort: Option<String>,
}

/// The user's choices in Claude's own settings, read again when the file has changed.
pub struct Settings {
    path: PathBuf,
    read: Mutex<Option<((SystemTime, u64), Defaults)>>,
}

impl Settings {
    pub fn new(claude_dir: &Path) -> Self {
        Self {
            path: claude_dir.join("settings.json"),
            read: Mutex::default(),
        }
    }

    /// Blocking.
    pub fn prompt_options(&self) -> PromptOptions {
        let defaults = self.defaults();
        let mut models: Vec<ModelOption> = MODELS
            .iter()
            .map(|&(value, label)| ModelOption {
                value: value.to_owned(),
                label: label.to_owned(),
            })
            .collect();
        if let Some(model) = &defaults.model
            && !models.iter().any(|m| m.value == *model)
        {
            models.push(ModelOption {
                value: model.clone(),
                label: label(model),
            });
        }
        PromptOptions {
            claude_manual: false,
            codex_manual: false,
            codex: false,
            models,
            efforts: EFFORTS.map(str::to_owned).to_vec(),
            default_model: defaults.model,
            default_effort: defaults.effort,
        }
    }

    pub fn bypass(&self, mode: Option<&str>) -> bool {
        match mode {
            Some(mode) => mode == "bypassPermissions",
            None => self.defaults().mode.as_deref() == Some("bypassPermissions"),
        }
    }

    /// An explicit manual policy may only replace more permissive defaults.
    pub fn can_ask_first(&self, mode: Option<&str>) -> bool {
        matches!(
            mode.map(str::to_owned)
                .or_else(|| self.defaults().mode)
                .as_deref(),
            Some("bypassPermissions" | "acceptEdits" | "auto")
        )
    }

    fn defaults(&self) -> Defaults {
        let mut read = lock(&self.read);
        let version = fs::metadata(&self.path)
            .and_then(|meta| Ok((meta.modified()?, meta.len())))
            .ok();
        let Some(version) = version else {
            *read = None;
            return Defaults::default();
        };
        if let Some((known, defaults)) = &*read
            && *known == version
        {
            return defaults.clone();
        }
        // The file may hold secrets: nothing else of it is kept, and errors are not quoted.
        let settings: Value = fs::read(&self.path)
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default();
        let field = |key: &str, valid: fn(&str) -> bool| {
            let value = settings.get(key)?.as_str()?;
            valid(value).then(|| value.to_owned())
        };
        let defaults = Defaults {
            mode: settings["permissions"]["defaultMode"]
                .as_str()
                .map(str::to_owned),
            model: field("model", |m| is_model(m) && m != "default"),
            effort: field("effortLevel", is_effort),
        };
        *read = Some((version, defaults.clone()));
        defaults
    }
}

/// `claude-opus-5-6[1m]` reads `Opus 5.6 (1M context)`. Other names stay as they are.
fn label(model: &str) -> String {
    let (name, suffix) = match model.strip_suffix("[1m]") {
        Some(name) => (name, " (1M context)"),
        None => (model, ""),
    };
    let is_alias = MODELS.iter().find(|(value, _)| *value == name);
    let name = match (is_alias, name.strip_prefix("claude-")) {
        (Some((_, label)), _) => (*label).to_owned(),
        (None, Some(rest)) => readable(rest),
        (None, None) => name.to_owned(),
    };
    name + suffix
}

fn readable(name: &str) -> String {
    let mut out = String::new();
    let mut after_number = false;
    for part in name.split('-') {
        let is_number = !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
        // A release date.
        if is_number && part.len() == 8 {
            continue;
        }
        if !out.is_empty() {
            out.push(if is_number && after_number { '.' } else { ' ' });
        }
        let mut chars = part.chars();
        out.extend(chars.next().map(|c| c.to_ascii_uppercase()));
        out.push_str(chars.as_str());
        after_number = is_number;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_names_pass() {
        let model = |name: &str| {
            check(&RunOptions {
                model: Some(name.into()),
                ..RunOptions::default()
            })
            .is_ok()
        };
        for good in [
            "opus",
            "opus[1m]",
            "claude-opus-5-6",
            "us.anthropic.claude:0",
            "arn:aws:x/y@z_1",
            &"x".repeat(100),
        ] {
            assert!(model(good), "{good}");
        }
        for bad in [
            "",
            "-p",
            "--dangerously-skip-permissions",
            "a b",
            "a\n",
            "é",
            "a;b",
            "$x",
            &"x".repeat(101),
        ] {
            assert!(!model(bad), "{bad}");
        }
        for (effort, good) in [
            ("xhigh", true),
            ("", false),
            ("High", false),
            ("--x", false),
        ] {
            let options = RunOptions {
                effort: Some(effort.into()),
                ..RunOptions::default()
            };
            assert_eq!(check(&options).is_ok(), good, "{effort}");
        }
    }

    #[test]
    fn labels() {
        for (model, expected) in [
            ("opus[1m]", "Opus (1M context)"),
            ("claude-opus-5-6", "Opus 5.6"),
            ("claude-haiku-4-5-20251001", "Haiku 4.5"),
            ("claude-sonnet-5[1m]", "Sonnet 5 (1M context)"),
            ("vendor/model", "vendor/model"),
        ] {
            assert_eq!(label(model), expected);
        }
    }

    #[test]
    fn no_override_of_an_already_restricted_mode() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings::new(dir.path());
        for mode in [
            None,
            Some("plan"),
            Some("dontAsk"),
            Some("manual"),
            Some("unknown"),
        ] {
            assert!(!settings.can_ask_first(mode));
        }
        assert!(settings.can_ask_first(Some("acceptEdits")));
    }

    #[test]
    fn defaults_follow_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let settings = Settings::new(dir.path());
        assert_eq!(settings.defaults(), Defaults::default());
        let path = dir.path().join("settings.json");
        let read = |text: &str| {
            fs::write(&path, text).unwrap();
            let defaults = settings.defaults();
            (defaults.model, defaults.effort)
        };
        assert_eq!(
            read(r#"{"model":"opus","effortLevel":"max","env":{"X":"secret"}}"#),
            (Some("opus".into()), Some("max".into()))
        );
        assert_eq!(read(r#"{"model":"--x","effortLevel":7}"#), (None, None));
        assert_eq!(read(r#"{"model":"default"}"#), (None, None));
        assert_eq!(read("{ broken"), (None, None));
        fs::remove_file(&path).unwrap();
        assert_eq!(settings.defaults(), Defaults::default());
    }
}
