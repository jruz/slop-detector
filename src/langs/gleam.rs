use std::fs;

use tree_sitter::{Node, Parser, Tree};

use crate::files::find_files;
use crate::types::{AppError, CheckResult, Violation};

const EXCLUDES: &[&str] = &["build"];
const GLEAM_PATTERNS: &[&str] = &["*.gleam"];
const GLEAM_TOML_PATTERNS: &[&str] = &["gleam.toml"];

struct GleamTomlRule {
    check: fn(toml: &toml::Value, path: &str) -> Vec<String>,
    hint: Option<&'static str>,
    name: &'static str,
}

const GLEAM_TOML_RULES: &[GleamTomlRule] = &[GleamTomlRule {
    check: check_exact_versions,
    hint: None,
    name: "exact-versions",
}];

struct GleamRule {
    check: fn(source: &str, tree: &Tree) -> Vec<String>,
    hint: Option<&'static str>,
    name: &'static str,
}

const GLEAM_RULES: &[GleamRule] = &[
    GleamRule {
        check: check_no_nolint,
        hint: Some("remove the directive; only avoid_panic on public main is allowed"),
        name: "no-nolint",
    },
    GleamRule {
        check: check_no_discarded_error_fields,
        hint: Some("log or propagate error details instead of discarding them"),
        name: "no-discarded-error-fields",
    },
    GleamRule {
        check: check_no_error_passthrough,
        hint: Some("use `use value <- result.try(expr)` to avoid re-wrapping"),
        name: "no-error-passthrough",
    },
    GleamRule {
        check: check_no_discarded_ok,
        hint: Some("use the Ok value or use `let assert Ok(Nil)` for unit"),
        name: "no-discarded-ok",
    },
    GleamRule {
        check: check_no_map_error_discard,
        hint: Some("use case with explicit Nil pattern instead of discarding the error"),
        name: "no-map-error-discard",
    },
    GleamRule {
        check: check_no_nested_call_args,
        hint: Some("assign the inner call to a local before passing it"),
        name: "no-nested-call-args",
    },
    GleamRule {
        check: check_no_ignored_error,
        hint: Some("handle or propagate the error; if the error is Nil use that instead of _"),
        name: "no-ignored-error",
    },
    GleamRule {
        check: check_no_let_assert_outside_main,
        hint: Some("use pattern matching or result.try instead"),
        name: "no-let-assert-outside-main",
    },
    GleamRule {
        check: check_no_nested_if,
        hint: Some("use multi-pattern case or bool.guard to flatten"),
        name: "no-nested-if",
    },
    GleamRule {
        check: check_no_nested_option,
        hint: Some("use `use value <- option.then(expr)` to flatten"),
        name: "no-nested-option",
    },
    GleamRule {
        check: check_no_nested_result,
        hint: Some("use `use value <- result.try(expr)` to flatten"),
        name: "no-nested-result",
    },
    GleamRule {
        check: check_no_unqualified_type_imports,
        hint: Some("import the module and qualify its types"),
        name: "no-unqualified-type-imports",
    },
    GleamRule {
        check: check_no_unqualified_value_imports,
        hint: Some("import the module and qualify its values and constructors"),
        name: "no-unqualified-value-imports",
    },
    GleamRule {
        check: check_no_unwrap,
        hint: Some("use pattern matching or let assert instead"),
        name: "no-unwrap",
    },
];

struct ParsedGleam {
    path: String,
    source: String,
    tree: Tree,
}

struct ParsedGleamToml {
    path: String,
    toml: toml::Value,
}

fn create_parser() -> Result<Parser, tree_sitter::LanguageError> {
    let mut parser = Parser::new();
    let language = tree_sitter_gleam::LANGUAGE.into();
    parser.set_language(&language)?;
    Ok(parser)
}

fn allowed_nolint(comment: Node<'_>, source: &str) -> bool {
    let bytes = source.as_bytes();
    if comment.utf8_text(bytes) != Ok("// nolint: avoid_panic") {
        return false;
    }
    let Some(parent) = comment.parent() else {
        return false;
    };
    if parent.kind() != "source_file" {
        return false;
    }
    let line_start = comment.start_byte() - comment.start_position().column;
    let Some(prefix) = source.get(line_start..comment.start_byte()) else {
        return false;
    };
    if !prefix.trim().is_empty() {
        return false;
    }
    let Some(function) = comment.next_named_sibling() else {
        return false;
    };
    if function.kind() != "function"
        || function.start_position().row != comment.end_position().row + 1
    {
        return false;
    }
    let Some(name) = function.child_by_field_name("name") else {
        return false;
    };
    let mut walker = function.walk();
    name.utf8_text(bytes) == Ok("main")
        && function.named_children(&mut walker).any(|child| {
            child.kind() == "visibility_modifier" && child.utf8_text(bytes) == Ok("pub")
        })
}

fn find_nolint(node: Node<'_>, source: &str, errors: &mut Vec<String>) {
    let bytes = source.as_bytes();
    if node.kind() == "comment"
        && let Ok(text) = node.utf8_text(bytes)
        && let Some(directive) = text.strip_prefix("//")
    {
        let directive = directive.trim_start();
        if let Some(suffix) = directive.strip_prefix("nolint")
            && (suffix.is_empty()
                || suffix.starts_with(':')
                || suffix.starts_with(char::is_whitespace))
            && !allowed_nolint(node, source)
        {
            let line = node.start_position().row + 1;
            errors.push(format!("line {line}: nolint directive"));
        }
    }
    let mut walker = node.walk();
    for child in node.named_children(&mut walker) {
        find_nolint(child, source, errors);
    }
}

fn check_no_nolint(source: &str, tree: &Tree) -> Vec<String> {
    let mut errors = Vec::new();
    let root = tree.root_node();
    find_nolint(root, source, &mut errors);
    errors
}

fn check_unqualified_imports(source: &str, tree: &Tree, types: bool) -> Vec<String> {
    let mut errors = Vec::new();
    let root = tree.root_node();
    let mut walker = root.walk();
    for import in root
        .named_children(&mut walker)
        .filter(|node| node.kind() == "import")
    {
        let Some(module) = import.child_by_field_name("module") else {
            continue;
        };
        let mut module_walker = module.walk();
        // Module names are hidden tokens in the grammar; the first child marks
        // the end of the first component (a slash or an intervening comment).
        let is_gleam = module.child(0).is_some_and(|next| {
            source
                .get(module.start_byte()..next.start_byte())
                .is_some_and(|component| component.trim() == "gleam")
        });
        if is_gleam
            && module
                .children(&mut module_walker)
                .any(|child| child.kind() == "/")
        {
            continue;
        }
        let Some(imports) = import.child_by_field_name("imports") else {
            continue;
        };
        let mut imports_walker = imports.walk();
        for item in imports
            .named_children(&mut imports_walker)
            .filter(|node| node.kind() == "unqualified_import")
        {
            let mut item_walker = item.walk();
            let is_type = item
                .children(&mut item_walker)
                .any(|child| child.kind() == "type");
            if is_type == types {
                let line = item.start_position().row + 1;
                let kind = if types {
                    "type"
                } else {
                    "value or constructor"
                };
                errors.push(format!("line {line}: unqualified {kind} import"));
            }
        }
    }
    errors
}

fn check_no_unqualified_type_imports(source: &str, tree: &Tree) -> Vec<String> {
    check_unqualified_imports(source, tree, true)
}

fn check_no_unqualified_value_imports(source: &str, tree: &Tree) -> Vec<String> {
    check_unqualified_imports(source, tree, false)
}

fn get_constructor_name<'tree>(
    node: Node<'tree>,
    source: &'tree [u8],
) -> Result<Option<&'tree str>, std::str::Utf8Error> {
    let mut walker = node.walk();
    for child in node.children(&mut walker) {
        if child.kind() == "constructor_name" {
            let name = child.utf8_text(source)?;
            let constructor_name = Some(name);
            return Ok(constructor_name);
        }
    }
    Ok(None)
}

fn extract_error_binding<'tree>(
    pattern_node: Node<'tree>,
    source: &'tree [u8],
) -> Result<Option<&'tree str>, std::str::Utf8Error> {
    let mut pattern_walker = pattern_node.walk();
    for child in pattern_node.children(&mut pattern_walker) {
        if child.kind() == "case_clause_pattern" {
            let mut child_walker = child.walk();
            for inner in child.children(&mut child_walker) {
                let constructor_name = get_constructor_name(inner, source)?;
                if inner.kind() == "record_pattern" && constructor_name == Some("Error") {
                    let mut inner_walker = inner.walk();
                    for arg_container in inner.children(&mut inner_walker) {
                        if arg_container.kind() == "record_pattern_arguments" {
                            let mut arguments_walker = arg_container.walk();
                            for arg in arg_container.children(&mut arguments_walker) {
                                if arg.kind() == "record_pattern_argument" {
                                    let mut arg_walker = arg.walk();
                                    for binding in arg.children(&mut arg_walker) {
                                        if binding.kind() == "discard"
                                            || binding.kind() == "identifier"
                                        {
                                            let binding_name = binding.utf8_text(source)?;
                                            let error_binding = Some(binding_name);
                                            return Ok(error_binding);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(None)
}

fn find_case_clauses<'tree>(node: Node<'tree>, clauses: &mut Vec<Node<'tree>>) {
    if node.kind() == "case_clause" {
        clauses.push(node);
    }
    let mut walker = node.walk();
    for child in node.children(&mut walker) {
        find_case_clauses(child, clauses);
    }
}

fn has_all_discarded_fields(node: Node<'_>) -> bool {
    let mut has_arguments = false;
    let mut all_discards = true;

    let mut node_walker = node.walk();
    for child in node.children(&mut node_walker) {
        if child.kind() == "record_pattern_arguments" {
            let mut arguments_walker = child.walk();
            for arg in child.children(&mut arguments_walker) {
                if arg.kind() == "record_pattern_argument" {
                    has_arguments = true;
                    let mut is_discard = false;
                    let mut arg_walker = arg.walk();
                    for inner in arg.children(&mut arg_walker) {
                        if inner.kind() == "discard" {
                            is_discard = true;
                            break;
                        }
                    }
                    if !is_discard {
                        all_discards = false;
                    }
                }
            }
        }
    }

    has_arguments && all_discards
}

fn find_discarded_error_fields(
    clause: Node<'_>,
    source: &[u8],
) -> Result<Vec<(usize, String)>, std::str::Utf8Error> {
    let mut results = Vec::new();

    let mut clause_walker = clause.walk();
    for child in clause.children(&mut clause_walker) {
        if child.kind() == "case_clause_patterns" {
            let mut patterns_walker = child.walk();
            for pattern in child.children(&mut patterns_walker) {
                if pattern.kind() == "case_clause_pattern" {
                    let mut branch_walker = pattern.walk();
                    for inner in pattern.children(&mut branch_walker) {
                        let constructor_name = get_constructor_name(inner, source)?;
                        if inner.kind() == "record_pattern" && constructor_name == Some("Error") {
                            let mut inner_walker = inner.walk();
                            for arg_container in inner.children(&mut inner_walker) {
                                if arg_container.kind() == "record_pattern_arguments" {
                                    let mut arguments_walker = arg_container.walk();
                                    for arg in arg_container.children(&mut arguments_walker) {
                                        if arg.kind() == "record_pattern_argument" {
                                            let mut arg_walker = arg.walk();
                                            for binding in arg.children(&mut arg_walker) {
                                                let binding_constructor =
                                                    get_constructor_name(binding, source)?;
                                                if binding.kind() == "record_pattern"
                                                    && has_all_discarded_fields(binding)
                                                    && let Some(name) = binding_constructor
                                                {
                                                    let line = binding.start_position().row + 1;
                                                    results.push((line, name.to_string()));
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    Ok(results)
}

fn check_no_discarded_error_fields(source: &str, tree: &Tree) -> Vec<String> {
    let source_bytes = source.as_bytes();
    let mut clauses = Vec::new();
    let root = tree.root_node();
    find_case_clauses(root, &mut clauses);

    let mut errors = Vec::new();
    for clause in clauses {
        match find_discarded_error_fields(clause, source_bytes) {
            Ok(findings) => {
                for (line, name) in findings {
                    errors.push(format!("line {line}: Error({name}) discards all fields"));
                }
            }
            Err(utf8_err) => {
                errors.push(format!("UTF-8 error: {utf8_err}"));
            }
        }
    }
    errors
}

fn check_clause_for_error_passthrough(
    clause: Node<'_>,
    source_bytes: &[u8],
) -> Result<Option<String>, std::str::Utf8Error> {
    let mut patterns_node = None;
    let mut body_node = None;
    let mut found_arrow = false;

    let mut clause_walker = clause.walk();
    for child in clause.children(&mut clause_walker) {
        match child.kind() {
            "case_clause_patterns" => patterns_node = Some(child),
            "->" => found_arrow = true,
            _ if found_arrow && body_node.is_none() => body_node = Some(child),
            _ => {}
        }
    }

    let (Some(patterns), Some(body)) = (patterns_node, body_node) else {
        return Ok(None);
    };

    let Some(binding) = extract_error_binding(patterns, source_bytes)? else {
        return Ok(None);
    };

    if binding.starts_with('_') {
        return Ok(None);
    }

    let body_str = body.utf8_text(source_bytes)?;
    let expected = format!("Error({binding})");

    if body_str.trim() == expected {
        let line = clause.start_position().row + 1;
        let message = format!("line {line}: Error({binding}) -> Error({binding})");
        let passthrough = Some(message);
        return Ok(passthrough);
    }

    Ok(None)
}

fn check_no_error_passthrough(source: &str, tree: &Tree) -> Vec<String> {
    let source_bytes = source.as_bytes();
    let mut clauses = Vec::new();
    let root = tree.root_node();
    find_case_clauses(root, &mut clauses);

    let mut errors = Vec::new();
    for clause in clauses {
        match check_clause_for_error_passthrough(clause, source_bytes) {
            Ok(Some(error)) => errors.push(error),
            Ok(None) => {}
            Err(utf8_err) => {
                errors.push(format!("UTF-8 error: {utf8_err}"));
            }
        }
    }
    errors
}

fn check_clause_for_ignored_error(
    clause: Node<'_>,
    source_bytes: &[u8],
) -> Result<Option<String>, std::str::Utf8Error> {
    let mut patterns_node = None;
    let mut body_node = None;
    let mut found_arrow = false;

    let mut clause_walker = clause.walk();
    for child in clause.children(&mut clause_walker) {
        match child.kind() {
            "case_clause_patterns" => patterns_node = Some(child),
            "->" => found_arrow = true,
            _ if found_arrow && body_node.is_none() => body_node = Some(child),
            _ => {}
        }
    }

    let (Some(patterns), Some(body)) = (patterns_node, body_node) else {
        return Ok(None);
    };

    let Some(binding) = extract_error_binding(patterns, source_bytes)? else {
        return Ok(None);
    };

    let body_str = body.utf8_text(source_bytes)?;

    if body_str.contains("panic as") {
        return Ok(None);
    }

    let is_discarded = binding.starts_with('_');
    let is_unused = !body_str.contains(binding);

    if is_discarded || is_unused {
        let line = clause.start_position().row + 1;
        let message = format!("line {line}: Error({binding}) not used");
        let ignored_error = Some(message);
        return Ok(ignored_error);
    }

    Ok(None)
}

fn check_no_ignored_error(source: &str, tree: &Tree) -> Vec<String> {
    let source_bytes = source.as_bytes();
    let mut clauses = Vec::new();
    let root = tree.root_node();
    find_case_clauses(root, &mut clauses);

    let mut errors = Vec::new();
    for clause in clauses {
        match check_clause_for_ignored_error(clause, source_bytes) {
            Ok(Some(error)) => errors.push(error),
            Ok(None) => {}
            Err(utf8_err) => {
                errors.push(format!("UTF-8 error: {utf8_err}"));
            }
        }
    }
    errors
}

fn find_function_calls<'tree>(node: Node<'tree>, calls: &mut Vec<Node<'tree>>) {
    if node.kind() == "function_call" {
        calls.push(node);
    }
    let mut walker = node.walk();
    for child in node.children(&mut walker) {
        find_function_calls(child, calls);
    }
}

fn find_case_expressions<'tree>(node: Node<'tree>, cases: &mut Vec<Node<'tree>>) {
    if node.kind() == "case" {
        cases.push(node);
    }
    let mut walker = node.walk();
    for child in node.children(&mut walker) {
        find_case_expressions(child, cases);
    }
}

fn case_has_pattern(node: Node<'_>, source: &[u8], pattern_name: &str) -> bool {
    let mut node_walker = node.walk();
    for child in node.children(&mut node_walker) {
        if child.kind() == "case_clauses" {
            let mut clauses_walker = child.walk();
            for clause in child.children(&mut clauses_walker) {
                if clause.kind() == "case_clause" {
                    let mut item_walker = clause.walk();
                    for part in clause.children(&mut item_walker) {
                        if part.kind() == "case_clause_patterns" {
                            let mut patterns_walker = part.walk();
                            for pattern in part.children(&mut patterns_walker) {
                                if pattern.kind() == "case_clause_pattern" {
                                    let mut record_walker = pattern.walk();
                                    for inner in pattern.children(&mut record_walker) {
                                        let constructor_name = get_constructor_name(inner, source);
                                        if inner.kind() == "record_pattern"
                                            && let Ok(Some(name)) = constructor_name
                                            && name == pattern_name
                                        {
                                            return true;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    false
}

fn find_cases_in_body<'tree>(
    body: Node<'tree>,
    cases: &mut Vec<Node<'tree>>,
    source: &[u8],
    ok_pattern: &str,
    err_pattern: &str,
) {
    if body.kind() == "case"
        && case_has_pattern(body, source, ok_pattern)
        && case_has_pattern(body, source, err_pattern)
    {
        cases.push(body);
        return;
    }
    let mut body_walker = body.walk();
    for child in body.children(&mut body_walker) {
        if child.kind() == "case"
            && case_has_pattern(child, source, ok_pattern)
            && case_has_pattern(child, source, err_pattern)
        {
            cases.push(child);
        } else {
            find_cases_in_body(child, cases, source, ok_pattern, err_pattern);
        }
    }
}

fn find_nested_cases_in_case<'tree>(
    case_node: Node<'tree>,
    nested: &mut Vec<Node<'tree>>,
    source: &[u8],
    ok_pattern: &str,
    err_pattern: &str,
) {
    let mut case_walker = case_node.walk();
    for child in case_node.children(&mut case_walker) {
        if child.kind() == "case_clauses" {
            let mut clauses_walker = child.walk();
            for clause in child.children(&mut clauses_walker) {
                if clause.kind() == "case_clause" {
                    let mut found_arrow = false;
                    let mut body_walker = clause.walk();
                    for part in clause.children(&mut body_walker) {
                        match (part.kind(), found_arrow) {
                            ("->", _) => found_arrow = true,
                            (_, true) => {
                                find_cases_in_body(part, nested, source, ok_pattern, err_pattern);
                            }
                            (_, false) => {}
                        }
                    }
                }
            }
        }
    }
}

fn check_nested_case(
    source: &str,
    tree: &Tree,
    ok_pattern: &str,
    err_pattern: &str,
) -> Vec<String> {
    let mut errors = Vec::new();
    let source_bytes = source.as_bytes();

    let mut cases = Vec::new();
    let root = tree.root_node();
    find_case_expressions(root, &mut cases);

    let top_level_cases: Vec<_> = cases
        .iter()
        .filter(|case| {
            case_has_pattern(**case, source_bytes, ok_pattern)
                && case_has_pattern(**case, source_bytes, err_pattern)
        })
        .collect();

    for case in top_level_cases {
        let mut nested = Vec::new();
        find_nested_cases_in_case(*case, &mut nested, source_bytes, ok_pattern, err_pattern);

        for nested_case in nested {
            let line = nested_case.start_position().row + 1;
            errors.push(format!(
                "line {line}: nested case on {ok_pattern}/{err_pattern}"
            ));
        }
    }

    errors
}

fn check_no_nested_result(source: &str, tree: &Tree) -> Vec<String> {
    check_nested_case(source, tree, "Ok", "Error")
}

fn check_no_nested_option(source: &str, tree: &Tree) -> Vec<String> {
    check_nested_case(source, tree, "Some", "None")
}

fn case_is_bool_match(node: Node<'_>, source: &[u8]) -> bool {
    case_has_pattern(node, source, "True") && case_has_pattern(node, source, "False")
}

fn find_bool_cases_in_body<'tree>(body: Node<'tree>, cases: &mut Vec<Node<'tree>>, source: &[u8]) {
    if body.kind() == "case" && case_is_bool_match(body, source) {
        cases.push(body);
        return;
    }
    let mut body_walker = body.walk();
    for child in body.children(&mut body_walker) {
        if child.kind() == "case" && case_is_bool_match(child, source) {
            cases.push(child);
        } else {
            find_bool_cases_in_body(child, cases, source);
        }
    }
}

fn find_nested_bool_cases<'tree>(
    case_node: Node<'tree>,
    nested: &mut Vec<Node<'tree>>,
    source: &[u8],
) {
    let mut case_walker = case_node.walk();
    for child in case_node.children(&mut case_walker) {
        if child.kind() == "case_clauses" {
            let mut clauses_walker = child.walk();
            for clause in child.children(&mut clauses_walker) {
                if clause.kind() == "case_clause" {
                    let mut found_arrow = false;
                    let mut body_walker = clause.walk();
                    for part in clause.children(&mut body_walker) {
                        match (part.kind(), found_arrow) {
                            ("->", _) => found_arrow = true,
                            (_, true) => find_bool_cases_in_body(part, nested, source),
                            (_, false) => {}
                        }
                    }
                }
            }
        }
    }
}

fn check_no_nested_if(source: &str, tree: &Tree) -> Vec<String> {
    let mut errors = Vec::new();
    let source_bytes = source.as_bytes();

    let mut cases = Vec::new();
    let root = tree.root_node();
    find_case_expressions(root, &mut cases);

    let top_level_bool_cases: Vec<_> = cases
        .iter()
        .filter(|case| case_is_bool_match(**case, source_bytes))
        .collect();

    for case in top_level_bool_cases {
        let mut nested = Vec::new();
        find_nested_bool_cases(*case, &mut nested, source_bytes);

        for nested_case in nested {
            let line = nested_case.start_position().row + 1;
            errors.push(format!("line {line}: nested case on Bool"));
        }
    }

    errors
}

fn is_map_error_call(node: Node<'_>, source: &[u8]) -> bool {
    let mut node_walker = node.walk();
    for child in node.children(&mut node_walker) {
        if child.kind() == "field_access" {
            let mut has_result = false;
            let mut has_map_error = false;
            let mut child_walker = child.walk();
            for inner in child.children(&mut child_walker) {
                if inner.kind() == "identifier"
                    && let Ok(text) = inner.utf8_text(source)
                    && text == "result"
                {
                    has_result = true;
                }
                if inner.kind() == "label"
                    && let Ok(text) = inner.utf8_text(source)
                    && text == "map_error"
                {
                    has_map_error = true;
                }
            }
            return has_result && has_map_error;
        }
    }
    false
}

fn body_has_identifier(node: Node<'_>, source: &[u8], name: &str) -> bool {
    if node.kind() == "identifier"
        && let Ok(text) = node.utf8_text(source)
        && text == name
    {
        return true;
    }
    let mut walker = node.walk();
    for child in node.children(&mut walker) {
        if body_has_identifier(child, source, name) {
            return true;
        }
    }
    false
}

fn fn_param_is_discarded_or_unused(node: Node<'_>, source: &[u8]) -> bool {
    let mut node_walker = node.walk();
    for child in node.children(&mut node_walker) {
        if child.kind() != "argument" {
            continue;
        }
        let mut child_walker = child.walk();
        for inner in child.children(&mut child_walker) {
            if inner.kind() != "anonymous_function" {
                continue;
            }
            let mut param_name: Option<String> = None;
            let mut is_discard = false;
            let mut body_node: Option<Node<'_>> = None;

            let mut inner_walker = inner.walk();
            for part in inner.children(&mut inner_walker) {
                if part.kind() == "function_parameters" {
                    let mut params_walker = part.walk();
                    for fp in part.children(&mut params_walker) {
                        if fp.kind() == "function_parameter" {
                            let mut fp_walker = fp.walk();
                            for binding in fp.children(&mut fp_walker) {
                                if binding.kind() == "discard" {
                                    is_discard = true;
                                }
                                if binding.kind() == "identifier"
                                    && let Ok(text) = binding.utf8_text(source)
                                {
                                    let parameter_name = text.to_string();
                                    param_name = Some(parameter_name);
                                }
                            }
                        }
                    }
                }
                if part.kind() == "function_body" {
                    body_node = Some(part);
                }
            }

            if is_discard {
                return true;
            }
            if let Some(name) = param_name
                && let Some(body) = body_node
                && !body_has_identifier(body, source, &name)
            {
                return true;
            }
        }
    }
    false
}

fn check_no_map_error_discard(source: &str, tree: &Tree) -> Vec<String> {
    let mut errors = Vec::new();
    let source_bytes = source.as_bytes();

    let mut calls = Vec::new();
    let root = tree.root_node();
    find_function_calls(root, &mut calls);

    for call in calls {
        if is_map_error_call(call, source_bytes) {
            let mut call_walker = call.walk();
            for child in call.children(&mut call_walker) {
                if child.kind() == "arguments"
                    && fn_param_is_discarded_or_unused(child, source_bytes)
                {
                    let line = call.start_position().row + 1;
                    errors.push(format!(
                        "line {line}: result.map_error with discarded param"
                    ));
                }
            }
        }
    }

    errors
}

fn check_no_nested_call_args(_source: &str, tree: &Tree) -> Vec<String> {
    let mut errors = Vec::new();
    let mut calls = Vec::new();
    let root = tree.root_node();
    find_function_calls(root, &mut calls);

    for call in calls {
        let Some(arguments) = call.child_by_field_name("arguments") else {
            continue;
        };

        let mut arguments_walker = arguments.walk();
        let has_nested = arguments
            .children(&mut arguments_walker)
            .filter(|child| child.kind() == "argument")
            .any(|argument| {
                argument
                    .child_by_field_name("value")
                    .is_some_and(|value| value.kind() == "function_call")
            });

        if has_nested {
            let line = call.start_position().row + 1;
            errors.push(format!("line {line}: nested call argument"));
        }
    }

    errors
}

fn is_unwrap_call(node: Node<'_>, source: &[u8]) -> bool {
    let mut node_walker = node.walk();
    for child in node.children(&mut node_walker) {
        if child.kind() == "field_access" {
            let mut child_walker = child.walk();
            for inner in child.children(&mut child_walker) {
                if inner.kind() == "label"
                    && let Ok(text) = inner.utf8_text(source)
                {
                    return text == "unwrap";
                }
            }
        }
    }
    false
}

const UNWRAP_MSG: &str = ".unwrap\x28)";

fn check_no_unwrap(source: &str, tree: &Tree) -> Vec<String> {
    let mut errors = Vec::new();
    let source_bytes = source.as_bytes();

    let mut calls = Vec::new();
    let root = tree.root_node();
    find_function_calls(root, &mut calls);

    for call in calls {
        if is_unwrap_call(call, source_bytes) {
            let line = call.start_position().row + 1;
            errors.push(format!("line {line}: {UNWRAP_MSG}"));
        }
    }

    errors
}

fn find_let_asserts<'tree>(node: Node<'tree>, asserts: &mut Vec<Node<'tree>>) {
    if node.kind() == "let_assert" {
        asserts.push(node);
    }
    let mut walker = node.walk();
    for child in node.children(&mut walker) {
        find_let_asserts(child, asserts);
    }
}

fn get_containing_function_name<'tree>(
    node: Node<'tree>,
    root: Node<'tree>,
    source: &'tree [u8],
) -> Option<&'tree str> {
    fn find_function_containing<'tree>(
        current: Node<'tree>,
        target_start: usize,
        target_end: usize,
        source: &'tree [u8],
    ) -> Option<&'tree str> {
        if current.kind() == "function" {
            let start = current.start_byte();
            let end = current.end_byte();
            if target_start >= start && target_end <= end {
                let mut current_walker = current.walk();
                for child in current.children(&mut current_walker) {
                    if child.kind() == "identifier"
                        && let Ok(text) = child.utf8_text(source)
                    {
                        return Some(text);
                    }
                }
            }
        }
        let mut current_walker = current.walk();
        for child in current.children(&mut current_walker) {
            if let Some(name) = find_function_containing(child, target_start, target_end, source) {
                return Some(name);
            }
        }
        None
    }

    let start = node.start_byte();
    let end = node.end_byte();
    find_function_containing(root, start, end, source)
}

fn check_no_let_assert_outside_main(source: &str, tree: &Tree) -> Vec<String> {
    let mut errors = Vec::new();
    let source_bytes = source.as_bytes();
    let root = tree.root_node();

    let mut asserts = Vec::new();
    find_let_asserts(root, &mut asserts);

    for assert_node in asserts {
        let fn_name = get_containing_function_name(assert_node, root, source_bytes);
        if fn_name != Some("main") {
            let line = assert_node.start_position().row + 1;
            errors.push(format!("line {line}: let assert outside main"));
        }
    }

    errors
}

fn let_assert_has_discarded_ok(node: Node<'_>, source: &[u8]) -> bool {
    let mut node_walker = node.walk();
    for child in node.children(&mut node_walker) {
        let constructor_name = get_constructor_name(child, source);
        let ok_pattern = Some("Ok");
        let expected_constructor = Ok(ok_pattern);
        let is_ok_pattern = constructor_name == expected_constructor;
        if child.kind() == "record_pattern" && is_ok_pattern {
            let mut child_walker = child.walk();
            for args in child.children(&mut child_walker) {
                if args.kind() == "record_pattern_arguments" {
                    let mut args_walker = args.walk();
                    for arg in args.children(&mut args_walker) {
                        if arg.kind() == "record_pattern_argument" {
                            let mut binding_walker = arg.walk();
                            for binding in arg.children(&mut binding_walker) {
                                if binding.kind() == "discard" {
                                    return true;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    false
}

fn check_no_discarded_ok(source: &str, tree: &Tree) -> Vec<String> {
    let mut errors = Vec::new();
    let source_bytes = source.as_bytes();

    let mut asserts = Vec::new();
    let root = tree.root_node();
    find_let_asserts(root, &mut asserts);

    for assert_node in asserts {
        if let_assert_has_discarded_ok(assert_node, source_bytes) {
            let line = assert_node.start_position().row + 1;
            errors.push(format!("line {line}: let assert Ok(_)"));
        }
    }

    errors
}

fn is_unpinned_version(version: &str) -> bool {
    let trimmed = version.trim();
    trimmed.starts_with(">=")
        || trimmed.starts_with('>')
        || trimmed.starts_with("<=")
        || trimmed.starts_with('<')
        || trimmed.starts_with("~>")
        || trimmed.contains(" and ")
        || trimmed.contains(" or ")
}

fn check_exact_versions(toml: &toml::Value, _path: &str) -> Vec<String> {
    let mut errors = Vec::new();

    let dep_sections = ["dependencies", "dev-dependencies"];

    for section in dep_sections {
        let Some(deps) = toml.get(section).and_then(toml::Value::as_table) else {
            continue;
        };

        for (name, value) in deps {
            let version = match value {
                toml::Value::String(ver) => {
                    let version_str = ver.as_str();
                    Some(version_str)
                }
                toml::Value::Table(table) => table.get("version").and_then(toml::Value::as_str),
                _ => None,
            };

            if let Some(ver) = version
                && is_unpinned_version(ver)
            {
                errors.push(format!("{section}.{name}: \"{ver}\" not pinned"));
            }
        }
    }

    errors
}

fn find(patterns: &[&str], excludes: &[&str]) -> (Vec<String>, Vec<AppError>) {
    match find_files(patterns, excludes) {
        Ok(found) => (found, vec![]),
        Err(err) => (
            vec![],
            vec![AppError::Glob {
                pattern: patterns.join(", "),
                message: err.to_string(),
            }],
        ),
    }
}

fn parse_gleam_tomls(paths: Vec<String>) -> (Vec<ParsedGleamToml>, Vec<AppError>) {
    let mut parsed = Vec::new();
    let mut errors = Vec::new();

    for path in paths {
        match fs::read_to_string(&path) {
            Ok(content) => match toml::from_str::<toml::Value>(&content) {
                Ok(toml) => parsed.push(ParsedGleamToml { path, toml }),
                Err(err) => errors.push(AppError::Parse {
                    file: path,
                    message: err.to_string(),
                }),
            },
            Err(err) => {
                let error = crate::types::read_error(path, &err);
                errors.push(error);
            }
        }
    }

    (parsed, errors)
}

fn run_gleam_toml_rules(files: &[ParsedGleamToml], rules: &[GleamTomlRule]) -> Vec<Violation> {
    files
        .iter()
        .flat_map(|file| {
            rules.iter().filter_map(|rule| {
                let errors = (rule.check)(&file.toml, &file.path);
                if errors.is_empty() {
                    return None;
                }
                Some(Violation {
                    errors,
                    file: file.path.clone(),
                    hint: rule.hint.map(String::from),
                    rule: rule.name.to_string(),
                })
            })
        })
        .collect()
}

fn parse_gleam(paths: Vec<String>, parser: &mut Parser) -> (Vec<ParsedGleam>, Vec<AppError>) {
    let mut parsed = Vec::new();
    let mut errors = Vec::new();

    for path in paths {
        match fs::read_to_string(&path) {
            Ok(source) => match parser.parse(&source, None) {
                Some(tree) => parsed.push(ParsedGleam { path, source, tree }),
                None => errors.push(AppError::Parse {
                    file: path,
                    message: "failed to parse".to_string(),
                }),
            },
            Err(err) => {
                let error = crate::types::read_error(path, &err);
                errors.push(error);
            }
        }
    }

    (parsed, errors)
}

fn run_gleam_rules(files: &[ParsedGleam], rules: &[GleamRule]) -> Vec<Violation> {
    files
        .iter()
        .flat_map(|file| {
            rules.iter().filter_map(|rule| {
                let errors = (rule.check)(&file.source, &file.tree);
                if errors.is_empty() {
                    return None;
                }
                Some(Violation {
                    errors,
                    file: file.path.clone(),
                    hint: rule.hint.map(String::from),
                    rule: rule.name.to_string(),
                })
            })
        })
        .collect()
}

pub fn check() -> CheckResult {
    let (gleam_paths, mut errors) = find(GLEAM_PATTERNS, EXCLUDES);
    let (gleam_toml_paths, toml_glob_errors) = find(GLEAM_TOML_PATTERNS, EXCLUDES);
    errors.extend(toml_glob_errors);

    let (parsed_gleam, gleam_errors) = match create_parser() {
        Ok(mut parser) => parse_gleam(gleam_paths, &mut parser),
        Err(err) => {
            errors.push(AppError::Parse {
                file: "gleam".to_string(),
                message: err.to_string(),
            });
            (Vec::new(), Vec::new())
        }
    };
    let (parsed_tomls, toml_errors) = parse_gleam_tomls(gleam_toml_paths);
    errors.extend(gleam_errors);
    errors.extend(toml_errors);

    let mut violations = run_gleam_rules(&parsed_gleam, GLEAM_RULES);
    let toml_violations = run_gleam_toml_rules(&parsed_tomls, GLEAM_TOML_RULES);
    violations.extend(toml_violations);

    CheckResult {
        skipped: Vec::new(),
        errors,
        file_count: parsed_gleam.len() + parsed_tomls.len(),
        violations,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read_fixture(name: &str) -> String {
        let path = format!("tests/fixtures/gleam/{name}");
        fs::read_to_string(&path).expect("fixture should exist")
    }

    fn parse_fixture(name: &str) -> (String, Tree) {
        let source = read_fixture(name);
        let mut parser = create_parser().expect("parser should load");
        let tree = parser.parse(&source, None).expect("should parse");
        (source, tree)
    }

    #[test]
    fn no_unqualified_type_imports_detects_violation() {
        let (source, tree) = parse_fixture("no-unqualified-type-imports.gleam");
        assert!(!tree.root_node().has_error());
        let errors = check_no_unqualified_type_imports(&source, &tree);
        assert_eq!(errors.len(), 4);
        assert!(
            errors
                .last()
                .is_some_and(|error| error.starts_with("line 4:"))
        );
    }

    #[test]
    fn no_unqualified_type_imports_allows_valid() {
        let (source, tree) = parse_fixture("valid-no-unqualified-type-imports.gleam");
        assert!(!tree.root_node().has_error());
        assert_eq!(
            check_no_unqualified_type_imports(&source, &tree),
            Vec::<String>::new()
        );
    }

    #[test]
    fn no_unqualified_value_imports_detects_violation() {
        let (source, tree) = parse_fixture("no-unqualified-value-imports.gleam");
        assert!(!tree.root_node().has_error());
        let errors = check_no_unqualified_value_imports(&source, &tree);
        assert_eq!(errors.len(), 6);
        assert!(
            errors
                .last()
                .is_some_and(|error| error.starts_with("line 5:"))
        );
    }

    #[test]
    fn no_unqualified_value_imports_allows_valid() {
        let (source, tree) = parse_fixture("valid-no-unqualified-value-imports.gleam");
        assert!(!tree.root_node().has_error());
        assert_eq!(
            check_no_unqualified_value_imports(&source, &tree),
            Vec::<String>::new()
        );
    }

    #[test]
    fn no_discarded_error_fields_detects_violation() {
        let (source, tree) = parse_fixture("no-discarded-error-fields.gleam");
        let errors = check_no_discarded_error_fields(&source, &tree);
        assert_eq!(errors.len(), 5);
    }

    #[test]
    fn no_discarded_error_fields_allows_valid() {
        let (source, tree) = parse_fixture("valid-no-discarded-error-fields.gleam");
        let errors = check_no_discarded_error_fields(&source, &tree);
        assert_eq!(errors, Vec::<String>::new());
    }

    #[test]
    fn no_discarded_ok_detects_violation() {
        let (source, tree) = parse_fixture("no-discarded-ok.gleam");
        let errors = check_no_discarded_ok(&source, &tree);
        assert_eq!(errors.len(), 1);
    }

    #[test]
    fn no_discarded_ok_allows_valid() {
        let (source, tree) = parse_fixture("valid-no-discarded-ok.gleam");
        let errors = check_no_discarded_ok(&source, &tree);
        assert_eq!(errors, Vec::<String>::new());
    }

    #[test]
    fn exact_versions_detects_violation() {
        let content = read_fixture("exact-versions.toml");
        let toml: toml::Value = toml::from_str(&content).expect("valid toml");
        let errors = check_exact_versions(&toml, "test");
        assert_eq!(errors.len(), 3);
    }

    #[test]
    fn exact_versions_allows_valid() {
        let content = read_fixture("valid-versions.toml");
        let toml: toml::Value = toml::from_str(&content).expect("valid toml");
        let errors = check_exact_versions(&toml, "test");
        assert_eq!(errors, Vec::<String>::new());
    }

    #[test]
    fn no_error_passthrough_detects_violation() {
        let (source, tree) = parse_fixture("no-error-passthrough.gleam");
        let errors = check_no_error_passthrough(&source, &tree);
        assert_eq!(errors.len(), 1);
    }

    #[test]
    fn no_error_passthrough_allows_valid() {
        let (source, tree) = parse_fixture("valid-no-error-passthrough.gleam");
        let errors = check_no_error_passthrough(&source, &tree);
        assert_eq!(errors, Vec::<String>::new());
    }

    #[test]
    fn no_ignored_error_detects_violation() {
        let (source, tree) = parse_fixture("no-ignored-error.gleam");
        let errors = check_no_ignored_error(&source, &tree);
        assert_eq!(errors.len(), 3);
    }

    #[test]
    fn no_ignored_error_allows_valid() {
        let (source, tree) = parse_fixture("valid-no-ignored-error.gleam");
        let errors = check_no_ignored_error(&source, &tree);
        assert_eq!(errors, Vec::<String>::new());
    }

    #[test]
    fn no_let_assert_outside_main_detects_violation() {
        let (source, tree) = parse_fixture("no-let-assert-outside-main.gleam");
        let errors = check_no_let_assert_outside_main(&source, &tree);
        assert_eq!(errors.len(), 1);
    }

    #[test]
    fn no_let_assert_outside_main_allows_valid() {
        let (source, tree) = parse_fixture("valid-no-let-assert-outside-main.gleam");
        let errors = check_no_let_assert_outside_main(&source, &tree);
        assert_eq!(errors, Vec::<String>::new());
    }

    #[test]
    fn no_nested_if_detects_violation() {
        let (source, tree) = parse_fixture("no-nested-if.gleam");
        let errors = check_no_nested_if(&source, &tree);
        assert_eq!(errors.len(), 1);
    }

    #[test]
    fn no_nested_if_allows_valid() {
        let (source, tree) = parse_fixture("valid-no-nested-if.gleam");
        let errors = check_no_nested_if(&source, &tree);
        assert_eq!(errors, Vec::<String>::new());
    }

    #[test]
    fn no_map_error_discard_detects_violation() {
        let (source, tree) = parse_fixture("no-map-error-discard.gleam");
        let errors = check_no_map_error_discard(&source, &tree);
        assert_eq!(errors.len(), 3);
    }

    #[test]
    fn no_map_error_discard_allows_valid() {
        let (source, tree) = parse_fixture("valid-no-map-error-discard.gleam");
        let errors = check_no_map_error_discard(&source, &tree);
        assert_eq!(errors, Vec::<String>::new());
    }

    #[test]
    fn no_nested_call_args_detects_violation() {
        let (source, tree) = parse_fixture("no-nested-call-args.gleam");
        let errors = check_no_nested_call_args(&source, &tree);
        assert_eq!(errors.len(), 1);
    }

    #[test]
    fn no_nested_call_args_allows_valid() {
        let (source, tree) = parse_fixture("valid-no-nested-call-args.gleam");
        let errors = check_no_nested_call_args(&source, &tree);
        assert_eq!(errors, Vec::<String>::new());
    }

    #[test]
    fn no_nested_option_detects_violation() {
        let (source, tree) = parse_fixture("no-nested-option.gleam");
        let errors = check_no_nested_option(&source, &tree);
        assert_eq!(errors.len(), 1);
    }

    #[test]
    fn no_nested_option_allows_valid() {
        let (source, tree) = parse_fixture("valid-no-nested-option.gleam");
        let errors = check_no_nested_option(&source, &tree);
        assert_eq!(errors, Vec::<String>::new());
    }

    #[test]
    fn no_nested_result_detects_violation() {
        let (source, tree) = parse_fixture("no-nested-result.gleam");
        let errors = check_no_nested_result(&source, &tree);
        assert_eq!(errors.len(), 1);
    }

    #[test]
    fn no_nested_result_allows_valid() {
        let (source, tree) = parse_fixture("valid-no-nested-result.gleam");
        let errors = check_no_nested_result(&source, &tree);
        assert_eq!(errors, Vec::<String>::new());
    }

    #[test]
    fn no_unwrap_detects_violation() {
        let (source, tree) = parse_fixture("no-unwrap.gleam");
        let errors = check_no_unwrap(&source, &tree);
        assert_eq!(errors.len(), 1);
    }

    #[test]
    fn no_unwrap_allows_valid() {
        let (source, tree) = parse_fixture("valid-no-unwrap.gleam");
        let errors = check_no_unwrap(&source, &tree);
        assert_eq!(errors, Vec::<String>::new());
    }
}
