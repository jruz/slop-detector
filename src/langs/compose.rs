use std::collections::BTreeMap;
use std::fs;

use crate::files;
use crate::types::{AppError, CheckResult, Violation};

const PATTERNS: &[&str] = &["compose.*.yaml"];

type SpannedValue = serde_saphyr::Spanned<serde_json::Value>;

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error(transparent)]
    Read(#[from] std::io::Error),
    #[error(transparent)]
    Parse(#[from] serde_saphyr::Error),
}

#[derive(serde::Deserialize)]
struct Compose {
    services: Option<BTreeMap<String, Service>>,
}

#[derive(serde::Deserialize)]
struct Service {
    environment: Option<SpannedValue>,
    docker: Option<Docker>,
}

#[derive(serde::Deserialize)]
struct Docker {
    build: Option<Build>,
    image: Option<serde_saphyr::Spanned<String>>,
}

#[derive(serde::Deserialize)]
struct Build {
    args: Option<SpannedValue>,
}

struct Rule {
    check: fn(&str, &Service) -> Vec<String>,
    hint: &'static str,
    name: &'static str,
}

const RULES: &[Rule] = &[
    Rule {
        check: check_no_env_passthrough,
        hint: "remove passthrough entries; Compose already loads variables from env files",
        name: "no-env-passthrough",
    },
    Rule {
        check: check_no_build_arg_interpolation,
        hint: "use an array of bare argument names, such as args: [NODE_VERSION]",
        name: "no-build-arg-interpolation",
    },
    Rule {
        check: check_no_latest_tag,
        hint: "pin to an exact version tag",
        name: "no-latest-tag",
    },
];

fn is_passthrough(key: &str, value: &str) -> bool {
    value
        .strip_prefix("${")
        .and_then(|reference| reference.strip_suffix('}'))
        == Some(key)
}

fn check_no_env_passthrough(name: &str, service: &Service) -> Vec<String> {
    let Some(environment) = &service.environment else {
        return vec![];
    };
    let line = environment.referenced.line();
    match &environment.value {
        serde_json::Value::Object(entries) => entries
            .iter()
            .filter(|(key, value)| value.as_str().is_some_and(|text| is_passthrough(key, text)))
            .map(|(key, _)| {
                format!("line {line}: services.{name}.environment.{key} is a passthrough")
            })
            .collect(),
        serde_json::Value::Array(entries) => entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let text = entry.as_str()?;
                if let Some((key, value)) = text.split_once('=')
                    && !is_passthrough(key, value)
                {
                    return None;
                }
                Some(format!(
                    "line {line}: services.{name}.environment[{index}] is a passthrough"
                ))
            })
            .collect(),
        _ => vec![],
    }
}

fn contains_interpolation(value: &serde_json::Value) -> bool {
    value.as_str().is_some_and(|text| text.contains("${"))
}

fn check_no_build_arg_interpolation(name: &str, service: &Service) -> Vec<String> {
    let Some(args) = service
        .docker
        .as_ref()
        .and_then(|docker| docker.build.as_ref())
        .and_then(|build| build.args.as_ref())
    else {
        return vec![];
    };
    let interpolated = match &args.value {
        serde_json::Value::Object(entries) => entries.values().any(contains_interpolation),
        serde_json::Value::Array(entries) => entries.iter().any(contains_interpolation),
        scalar => contains_interpolation(scalar),
    };
    if !interpolated {
        return vec![];
    }
    let line = args.referenced.line();
    vec![format!(
        "line {line}: services.{name}.docker.build.args uses interpolation"
    )]
}

fn check_no_latest_tag(_name: &str, service: &Service) -> Vec<String> {
    let Some(image) = service
        .docker
        .as_ref()
        .and_then(|docker| docker.image.as_ref())
    else {
        return vec![];
    };
    let value = image.value.as_str();
    let after_registry = value.rsplit_once('/').map_or(value, |(_, name)| name);
    let has_pinned_tag = after_registry
        .split_once(':')
        .is_some_and(|(_, tag)| tag != "latest");
    if value.is_empty() || has_pinned_tag {
        return vec![];
    }
    let line = image.referenced.line();
    vec![format!("line {line}: {value} is not pinned")]
}

fn parse(path: &str) -> Result<Compose, Error> {
    let source = fs::read_to_string(path)?;
    let compose = serde_saphyr::from_str(&source)?;
    Ok(compose)
}

fn app_error(file: String, error: Error) -> AppError {
    match error {
        Error::Read(error) => crate::types::read_error(file, &error),
        Error::Parse(error) => {
            let message = match error.location() {
                Some(location) => {
                    let line = location.line();
                    let column = location.column();
                    format!("invalid Compose YAML at line {line}, column {column}")
                }
                None => String::from("invalid Compose YAML"),
            };
            AppError::Parse { file, message }
        }
    }
}

fn run_rules(path: &str, compose: &Compose) -> Vec<Violation> {
    let Some(services) = &compose.services else {
        return vec![];
    };
    RULES
        .iter()
        .filter_map(|rule| {
            let errors: Vec<String> = services
                .iter()
                .flat_map(|(name, service)| (rule.check)(name, service))
                .collect();
            if errors.is_empty() {
                return None;
            }
            let hint = rule.hint.to_string();
            Some(Violation {
                errors,
                file: path.to_string(),
                hint: Some(hint),
                rule: rule.name.to_string(),
            })
        })
        .collect()
}

pub fn check() -> CheckResult {
    let mut result = CheckResult {
        skipped: Vec::new(),
        errors: vec![],
        file_count: 0,
        violations: vec![],
    };
    let paths = match files::find_files(PATTERNS, &[]) {
        Ok(paths) => paths,
        Err(error) => {
            result.errors.push(AppError::Glob {
                pattern: PATTERNS.join(", "),
                message: error.to_string(),
            });
            return result;
        }
    };
    for path in paths {
        match parse(&path) {
            Ok(compose) => {
                result.file_count += 1;
                let violations = run_rules(&path, &compose);
                result.violations.extend(violations);
            }
            Err(error) => {
                let error = app_error(path, error);
                result.errors.push(error);
            }
        }
    }
    result
}
