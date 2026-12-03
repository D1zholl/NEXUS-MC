use std::collections::HashMap;

use regex::Regex;

use crate::minecraft_core::types::{Argument, ArgumentValue, OsRule, Rule, VersionRange};

/// Mojang metadata rules only distinguish Windows/macOS/Linux and x86/ARM.
/// NEXUS MC targets Windows x64, but keeping this as a function makes the
/// rule engine testable and ready for other builds.
pub fn platform_name() -> &'static str {
    if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "osx"
    } else {
        "linux"
    }
}

pub fn platform_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" | "amd64" => "x86_64",
        "aarch64" => "arm64",
        "x86" | "i686" => "x86",
        other => other,
    }
}

fn platform_version() -> String {
    // Windows 10 and 11 both report kernel version 10.0.x. Mojang rules use
    // this for minimum builds; an environment override helps diagnostics.
    std::env::var("NEXUSMC_WINDOWS_VERSION").unwrap_or_else(|_| "10.0.22631".to_string())
}

pub fn rules_allow(rules: &[Rule], features: &HashMap<String, bool>) -> bool {
    if rules.is_empty() {
        return true;
    }
    let mut allowed = false;
    for rule in rules {
        if rule_matches(rule, features) {
            match rule.action.as_str() {
                "allow" => allowed = true,
                "disallow" => allowed = false,
                other => log::warn!("Неизвестное действие правила Minecraft: {other}"),
            }
        }
    }
    allowed
}

pub fn rule_matches(rule: &Rule, features: &HashMap<String, bool>) -> bool {
    if let Some(os) = &rule.os {
        if !os_matches(os) {
            return false;
        }
    }
    if let Some(required) = &rule.features {
        for (name, expected) in required {
            if features.get(name).copied().unwrap_or(false) != *expected {
                return false;
            }
        }
    }
    true
}

fn os_matches(os: &OsRule) -> bool {
    if let Some(name) = &os.name {
        if !name.eq_ignore_ascii_case(platform_name()) {
            return false;
        }
    }
    if let Some(arch) = &os.arch {
        let actual = platform_arch();
        let matches = match arch.to_ascii_lowercase().as_str() {
            "x86" => actual == "x86",
            "x86_64" | "amd64" => actual == "x86_64",
            "arm64" | "aarch64" => actual == "arm64",
            other => other == actual.to_ascii_lowercase(),
        };
        if !matches {
            return false;
        }
    }
    let version = platform_version();
    if let Some(regex) = &os.version {
        match Regex::new(regex) {
            Ok(regex) if regex.is_match(&version) => {}
            Ok(_) => return false,
            Err(error) => {
                log::warn!("Некорректное регулярное выражение версии Windows {regex}: {error}");
                return false;
            }
        }
    }
    if let Some(range) = &os.version_range {
        if !version_in_range(&version, range) {
            return false;
        }
    }
    true
}

fn version_in_range(version: &str, range: &VersionRange) -> bool {
    if let Some(min) = &range.min {
        if compare_versions(version, min).is_lt() {
            return false;
        }
    }
    if let Some(max) = &range.max {
        if compare_versions(version, max).is_gt() {
            return false;
        }
    }
    true
}

fn compare_versions(left: &str, right: &str) -> std::cmp::Ordering {
    let left = numeric_parts(left);
    let right = numeric_parts(right);
    let count = left.len().max(right.len());
    for index in 0..count {
        let left = left.get(index).copied().unwrap_or(0);
        let right = right.get(index).copied().unwrap_or(0);
        match left.cmp(&right) {
            std::cmp::Ordering::Equal => {}
            other => return other,
        }
    }
    std::cmp::Ordering::Equal
}

fn numeric_parts(value: &str) -> Vec<u64> {
    value
        .split(|character: char| !character.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .filter_map(|part| part.parse().ok())
        .collect()
}

pub fn collect_arguments(arguments: &[Argument], features: &HashMap<String, bool>) -> Vec<String> {
    let mut result = Vec::new();
    for argument in arguments {
        match argument {
            Argument::Plain(value) => result.push(value.clone()),
            Argument::Conditional { rules, value } => {
                if rules_allow(rules, features) {
                    match value {
                        ArgumentValue::One(value) => result.push(value.clone()),
                        ArgumentValue::Many(values) => result.extend(values.iter().cloned()),
                    }
                }
            }
        }
    }
    result
}

pub fn substitute(template: &str, variables: &HashMap<String, String>) -> String {
    let mut result = template.to_string();
    for (name, value) in variables {
        result = result.replace(&format!("${{{name}}}"), value);
    }
    if let Ok(regex) = Regex::new(r"\$\{([^}]+)\}") {
        for capture in regex.captures_iter(&result) {
            log::warn!(
                "Неизвестная переменная аргумента Minecraft: ${{{}}}",
                &capture[1]
            );
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn features() -> HashMap<String, bool> {
        HashMap::new()
    }

    fn rule(action: &str, os: Option<&str>, arch: Option<&str>) -> Rule {
        Rule {
            action: action.to_string(),
            os: if os.is_some() || arch.is_some() {
                Some(OsRule {
                    name: os.map(str::to_string),
                    arch: arch.map(str::to_string),
                    version: None,
                    version_range: None,
                })
            } else {
                None
            },
            features: None,
        }
    }

    #[test]
    fn default_allow_and_platform_rules() {
        assert!(rules_allow(&[], &features()));
        assert!(rules_allow(
            &[rule("allow", Some("windows"), None)],
            &features()
        ));
        assert!(rules_allow(
            &[
                rule("allow", Some("windows"), None),
                rule("disallow", Some("windows"), Some("x86"))
            ],
            &features()
        ));
        assert!(!rules_allow(
            &[rule("allow", Some("osx"), None)],
            &features()
        ));
        assert!(!rules_allow(
            &[rule("allow", Some("windows"), Some("x86"))],
            &features()
        ));
    }

    #[test]
    fn feature_rules_use_false_by_default() {
        let mut rule = rule("allow", Some("windows"), None);
        rule.features = Some(HashMap::from([("is_demo_user".to_string(), true)]));
        assert!(!rules_allow(&[rule.clone()], &features()));
        let mut enabled = features();
        enabled.insert("is_demo_user".to_string(), true);
        assert!(rules_allow(&[rule], &enabled));
    }

    #[test]
    fn arguments_are_filtered_and_substituted() {
        let args = vec![
            Argument::Plain("--username".into()),
            Argument::Plain("${auth_player_name}".into()),
            Argument::Conditional {
                rules: vec![rule("allow", Some("windows"), None)],
                value: ArgumentValue::One("--windows".into()),
            },
            Argument::Conditional {
                rules: vec![rule("allow", Some("osx"), None)],
                value: ArgumentValue::One("--mac".into()),
            },
        ];
        let collected = collect_arguments(&args, &features());
        assert_eq!(
            collected,
            vec!["--username", "${auth_player_name}", "--windows"]
        );
        let variables = HashMap::from([("auth_player_name".to_string(), "Steve".to_string())]);
        assert_eq!(substitute(&collected[1], &variables), "Steve");
    }

    #[test]
    fn version_range_comparison() {
        let range = VersionRange {
            min: Some("10.0.17134".into()),
            max: None,
        };
        assert!(version_in_range("10.0.22631", &range));
        assert!(!version_in_range("10.0.10240", &range));
    }
}
