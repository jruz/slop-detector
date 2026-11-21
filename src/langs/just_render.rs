use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;
use serde_json::Value;
use tree_sitter::Node;

use crate::types::AppError;

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("source path is unavailable in Just JSON")]
    SourcePathUnavailable,
    #[error("{0}")]
    Static(&'static str),
    #[error("recipe line {line}: {source}")]
    Line { line: usize, source: Box<Self> },
    #[error(transparent)]
    ReferenceEncoding(#[from] std::str::Utf8Error),
    #[error("invalid Just reference at column {column}")]
    ReferenceString { column: usize },
    #[error("function requires runtime or unsupported evaluation")]
    RuntimeFunction,
    #[error("expression requires runtime or unsupported evaluation")]
    RuntimeExpression,
}

#[derive(Deserialize)]
struct Module {
    assignments: BTreeMap<String, Assignment>,
    modules: BTreeMap<String, Self>,
    recipes: BTreeMap<String, Recipe>,
    settings: Settings,
    source: PathBuf,
}

#[derive(Deserialize)]
struct Settings {
    no_cd: bool,
    working_directory: Option<PathBuf>,
}

#[derive(Deserialize)]
struct Assignment {
    value: Value,
}

#[derive(Deserialize)]
struct Recipe {
    attributes: Vec<Value>,
    body: Vec<Vec<Fragment>>,
    namepath: String,
    parameters: Vec<Parameter>,
    shebang: bool,
}

#[derive(Deserialize)]
struct Parameter {
    name: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Fragment {
    Text(String),
    Interpolation([Value; 1]),
}

pub struct NushellRecipe {
    pub path: String,
    pub name: String,
    pub source: String,
    pub directory: PathBuf,
}

struct Context<'recipe> {
    root: &'recipe Path,
    module: &'recipe Module,
    recipe: &'recipe Recipe,
}

fn parent(path: &Path) -> Result<&Path, Error> {
    let missing = Error::Static("Justfile has no parent directory");
    path.parent().ok_or(missing)
}

fn builtin(name: &str, context: &Context<'_>) -> Result<String, Error> {
    let path = match name {
        "justfile_directory" => parent(context.root)?,
        "justfile" => context.root,
        "module_directory" => parent(&context.module.source)?,
        "module_file" => &context.module.source,
        "source_directory" | "source_file" => return Err(Error::SourcePathUnavailable),
        _ => return Err(Error::RuntimeFunction),
    };
    let text = path.to_string_lossy().into_owned();
    Ok(text)
}

fn variable(name: &str, context: &Context<'_>, active: &[&str]) -> Result<String, Error> {
    if context
        .recipe
        .parameters
        .iter()
        .any(|parameter| parameter.name == name)
    {
        let error = Error::Static("recipe parameter requires runtime arguments");
        return Err(error);
    }
    if active.contains(&name) {
        let error = Error::Static("cyclic Just variable");
        return Err(error);
    }
    let missing = Error::Static("variable is not a local static assignment");
    let assignment = context.module.assignments.get(name).ok_or(missing)?;
    let next = [active, &[name]].concat();
    evaluate(&assignment.value, context, &next)
}

fn evaluate(value: &Value, context: &Context<'_>, active: &[&str]) -> Result<String, Error> {
    if let Some(text) = value.as_str() {
        let owned = text.to_owned();
        return Ok(owned);
    }
    let operation = value.as_array().ok_or(Error::RuntimeExpression)?;
    match operation.as_slice() {
        [operator, name] if operator == "call" => {
            let invalid = Error::Static("invalid Just function name");
            let function = name.as_str().ok_or(invalid)?;
            builtin(function, context)
        }
        [operator, name] if operator == "variable" => {
            let invalid = Error::Static("invalid Just variable name");
            let name = name.as_str().ok_or(invalid)?;
            variable(name, context, active)
        }
        [operator, left, right] if operator == "concatenate" => {
            let prefix = evaluate(left, context, active)?;
            let suffix = evaluate(right, context, active)?;
            let joined = format!("{prefix}{suffix}");
            Ok(joined)
        }
        [operator, left, right] if operator == "join" => {
            let prefix = if left.is_null() {
                String::new()
            } else {
                evaluate(left, context, active)?
            };
            let suffix = evaluate(right, context, active)?;
            let joined = format!("{prefix}/{suffix}");
            Ok(joined)
        }
        _ => Err(Error::RuntimeExpression),
    }
}

fn render_line(fragments: &[Fragment], context: &Context<'_>) -> Result<String, Error> {
    let mut line = String::new();
    for fragment in fragments {
        match fragment {
            Fragment::Text(text) => line.push_str(text),
            Fragment::Interpolation([expression]) => {
                let text = evaluate(expression, context, &[])?;
                if text.contains(['\n', '\r']) {
                    let error = Error::Static("multiline interpolation is not supported");
                    return Err(error);
                }
                line.push_str(&text);
            }
        }
    }
    Ok(line)
}

fn working_directory(context: &Context<'_>) -> Result<PathBuf, Error> {
    let settings = &context.module.settings;
    let attributes = &context.recipe.attributes;
    if settings.no_cd || attributes.iter().any(|attribute| attribute == "no-cd") {
        let error = Error::Static("no-cd working directory depends on the invocation");
        return Err(error);
    }
    let base = parent(&context.module.source)?;
    let directory = match &settings.working_directory {
        Some(path) => base.join(path),
        None => base.to_path_buf(),
    };
    let recipe_override = attributes
        .iter()
        .find_map(|attribute| attribute.get("working-directory").and_then(Value::as_str));
    match recipe_override {
        Some(path) => {
            let resolved = directory.join(path);
            Ok(resolved)
        }
        None => Ok(directory),
    }
}

fn is_nushell(recipe: &Recipe) -> bool {
    if !recipe.shebang {
        return false;
    }
    let Some(Fragment::Text(shebang)) = recipe.body.first().and_then(|line| line.first()) else {
        return false;
    };
    let Some(command) = shebang.strip_prefix("#!") else {
        return false;
    };
    let mut words = command.split_whitespace();
    let executable = words.next().and_then(|word| Path::new(word).file_name());
    match executable.and_then(|name| name.to_str()) {
        Some("nu") => true,
        Some("env") => words.find(|word| !word.starts_with('-')) == Some("nu"),
        _ => false,
    }
}

fn render(context: &Context<'_>, path: &str) -> Result<NushellRecipe, Error> {
    let lines: Vec<_> = context
        .recipe
        .body
        .iter()
        .enumerate()
        .map(|(index, line)| match render_line(line, context) {
            Err(error) if !matches!(error, Error::SourcePathUnavailable) => {
                let source = Box::new(error);
                Err(Error::Line {
                    line: index + 1,
                    source,
                })
            }
            outcome => outcome,
        })
        .collect::<Result<_, _>>()?;
    let source = lines.join("\n");
    let directory = working_directory(context)?;
    Ok(NushellRecipe {
        path: path.to_owned(),
        name: context.recipe.namepath.clone(),
        source,
        directory,
    })
}

fn collect_recipes(
    root: &Path,
    module: &Module,
    path: &str,
    recipes: &mut Vec<NushellRecipe>,
    errors: &mut Vec<AppError>,
) {
    for recipe in module.recipes.values().filter(|recipe| is_nushell(recipe)) {
        let context = Context {
            root,
            module,
            recipe,
        };
        match render(&context, path) {
            Ok(rendered) => recipes.push(rendered),
            Err(error) => {
                if !matches!(error, Error::SourcePathUnavailable) {
                    let diagnostic = AppError::Recipe {
                        file: path.to_owned(),
                        recipe: recipe.namepath.clone(),
                        message: error.to_string(),
                    };
                    errors.push(diagnostic);
                }
            }
        }
    }
    for child in module.modules.values() {
        collect_recipes(root, child, path, recipes, errors);
    }
}

fn error_location(stderr: &str) -> Option<(&str, &str)> {
    let location = stderr.lines().find_map(|line| {
        let trimmed = line.trim_start();
        trimmed.strip_prefix("\u{2014}\u{2014}\u{25b6} ")
    })?;
    let (file_and_line, column) = location.rsplit_once(':')?;
    let (_, line) = file_and_line.rsplit_once(':')?;
    if [line, column]
        .iter()
        .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return Some((line, column));
    }
    None
}

fn dump(path: &str) -> Result<Module, AppError> {
    let absolute = match fs::canonicalize(path) {
        Ok(absolute) => absolute,
        Err(error) => {
            let diagnostic = read_error(path, &error);
            return Err(diagnostic);
        }
    };
    let output = Command::new("just")
        .args([
            "--no-dotenv",
            "--color",
            "never",
            "--dump",
            "--dump-format",
            "json",
            "--justfile",
        ])
        .arg(absolute)
        .output();
    let output = match output {
        Ok(output) => output,
        Err(error) => {
            return Err(AppError::Read {
                file: path.to_owned(),
                kind: error.kind(),
                message: format!("could not run `just --dump`: {error}"),
            });
        }
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let message = match error_location(&stderr) {
            Some((line, column)) => {
                format!("Just rejected the Justfile at line {line}, column {column}")
            }
            None => format!("Just could not dump the Justfile ({})", output.status),
        };
        return Err(AppError::Parse {
            file: path.to_owned(),
            message,
        });
    }
    match serde_json::from_slice(&output.stdout) {
        Ok(module) => Ok(module),
        Err(error) => Err(AppError::Parse {
            file: path.to_owned(),
            message: format!(
                "invalid Just JSON at line {}, column {}",
                error.line(),
                error.column()
            ),
        }),
    }
}

pub fn extract(path: &str) -> (Vec<NushellRecipe>, Vec<AppError>) {
    match dump(path) {
        Ok(module) => {
            let mut recipes = Vec::new();
            let mut errors = Vec::new();
            collect_recipes(&module.source, &module, path, &mut recipes, &mut errors);
            (recipes, errors)
        }
        Err(error) => (Vec::new(), vec![error]),
    }
}

fn read_error(path: &str, error: &std::io::Error) -> AppError {
    let file = path.to_owned();
    crate::types::read_error(file, error)
}

fn directive_paths(node: Node<'_>, directory: &Path, source: &str) -> Result<Vec<PathBuf>, Error> {
    let mut cursor = node.walk();
    let bytes = source.as_bytes();
    if let Some(string) = node
        .named_children(&mut cursor)
        .find(|child| child.kind() == "string")
    {
        let literal = string.utf8_text(bytes)?;
        let path = if let Some(inner) = literal
            .strip_prefix('\'')
            .and_then(|text| text.strip_suffix('\''))
        {
            inner.to_owned()
        } else {
            match serde_json::from_str::<String>(literal) {
                Ok(path) => path,
                Err(error) => {
                    let diagnostic = Error::ReferenceString {
                        column: error.column(),
                    };
                    return Err(diagnostic);
                }
            }
        };
        let resolved = directory.join(path);
        return Ok(vec![resolved]);
    }
    let Some(name) = node.child_by_field_name("name") else {
        let empty = Vec::new();
        return Ok(empty);
    };
    let name = name.utf8_text(bytes)?;
    let candidates = [
        format!("{name}.just"),
        format!("{name}/mod.just"),
        format!("{name}/justfile"),
        format!("{name}/.justfile"),
    ]
    .into_iter()
    .map(|path| directory.join(path))
    .collect();
    Ok(candidates)
}

pub fn references(path: &str, source: &str, root: Node<'_>) -> Result<HashSet<PathBuf>, AppError> {
    let absolute = match fs::canonicalize(path) {
        Ok(absolute) => absolute,
        Err(error) => {
            let diagnostic = read_error(path, &error);
            return Err(diagnostic);
        }
    };
    let parse_error = |error: Error| AppError::Parse {
        file: path.to_owned(),
        message: error.to_string(),
    };
    let directory = parent(&absolute).map_err(parse_error)?;
    let mut references = HashSet::new();
    let mut cursor = root.walk();
    for node in root
        .named_children(&mut cursor)
        .filter(|node| matches!(node.kind(), "module" | "import"))
    {
        let candidates = directive_paths(node, directory, source).map_err(parse_error)?;
        for candidate in candidates {
            match fs::canonicalize(candidate) {
                Ok(found) => {
                    references.insert(found);
                    break;
                }
                Err(error) => {
                    if error.kind() != std::io::ErrorKind::NotFound {
                        let diagnostic = read_error(path, &error);
                        return Err(diagnostic);
                    }
                }
            }
        }
    }
    Ok(references)
}
