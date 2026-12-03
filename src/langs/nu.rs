use std::collections::HashSet;
use std::fs;
use std::path::Path;

use nu_cmd_extra::extra::add_extra_command_context;
use nu_cmd_lang::create_default_context;
use nu_command::add_shell_command_context;
use nu_parser::parse;
use nu_protocol::ast::{
    Block, Call, Comparison, Expr, Expression, ExternalArgument, Operator, PathMember,
    Traverse as _,
};
use nu_protocol::casing::Casing;
use nu_protocol::engine::{EngineState, StateWorkingSet};
use nu_protocol::{BlockId, Span, Value, VarId};
use nu_std::load_standard_library;

use crate::files::{find_files, has_shebang};
use crate::langs::just;
use crate::types::{self, AnalysisCategory, AppError, CheckResult, Violation};

const EXCLUDES: &[&str] = &["target", "node_modules"];
const PATTERNS: &[&str] = &["*"];

struct Analysis<'ast> {
    base: usize,
    block: &'ast Block,
    source: &'ast str,
    working_set: &'ast StateWorkingSet<'ast>,
}

struct Rule {
    check: fn(&Analysis<'_>) -> Vec<String>,
    hint: Option<&'static str>,
    name: &'static str,
}

const RULES: &[Rule] = &[
    Rule {
        check: check_no_test_main,
        hint: Some("remove `main`; the test runner discovers and runs `test-` functions"),
        name: "no-test-main",
    },
    Rule {
        check: check_test_has_discoverable_test,
        hint: Some("define a top-level test function starting with `test-`"),
        name: "no-undiscovered-tests",
    },
    Rule {
        check: check_no_catch_exit,
        hint: Some(
            "remove the `try`; an uncaught error already halts with a non-zero exit \
             and keeps the original span",
        ),
        name: "no-catch-exit",
    },
    Rule {
        check: check_no_complete_rethrow,
        hint: Some("drop `| complete`; a failing external command already raises an error"),
        name: "no-complete-rethrow",
    },
    Rule {
        check: check_no_config_file,
        hint: Some(
            "drop `--no-config-file`; non-interactive Nushell skips startup configuration by default",
        ),
        name: "no-config-file",
    },
    Rule {
        check: check_no_curl,
        hint: Some("use Nushell's built-in `http` commands, such as `http get` or `http post`"),
        name: "no-curl",
    },
    Rule {
        check: check_no_error_make,
        hint: Some("use `log error` with an actionable message, followed by `exit 1`"),
        name: "no-error-make",
    },
    Rule {
        check: check_no_external_in_each,
        hint: Some(
            "use a `for` loop; externals inside closures lose the exit code \
             and produce a noisy trace",
        ),
        name: "no-external-in-each",
    },
    Rule {
        check: check_no_ignore_errors,
        hint: Some("drop `--ignore-errors`; handle the failure or let it halt the script"),
        name: "no-ignore-errors",
    },
    Rule {
        check: check_no_print_stderr,
        hint: Some("use `log error`, `log warning` or `log info` from `use std/log`"),
        name: "no-print-stderr",
    },
    Rule {
        check: check_no_reduce,
        hint: Some("use a `for` loop with a `mut` variable"),
        name: "no-reduce",
    },
];

const EXEMPT_FILES: &[(&str, &[&str])] = &[("no-print-stderr", &["log.nu", "sandbox.nu"])];

fn line_in(source: &str, base: usize, span: Span) -> usize {
    let offset = span.start.saturating_sub(base);
    source
        .get(..offset)
        .map_or(1, |head| head.matches('\n').count() + 1)
}

fn line_of(analysis: &Analysis<'_>, span: Span) -> usize {
    line_in(analysis.source, analysis.base, span)
}

fn call_if_named<'ast>(
    working_set: &StateWorkingSet<'_>,
    name: &str,
    expr: &'ast Expression,
) -> Vec<&'ast Call> {
    match &expr.expr {
        Expr::Call(call) if working_set.get_decl(call.decl_id).name() == name => {
            vec![call.as_ref()]
        }
        _ => vec![],
    }
}

fn calls_in<'ast>(
    working_set: &'ast StateWorkingSet<'_>,
    block: &'ast Block,
    name: &str,
) -> Vec<&'ast Call> {
    let mut found = Vec::new();
    block.flat_map(
        working_set,
        &|expr| call_if_named(working_set, name, expr),
        &mut found,
    );
    found
}

fn block_of<'ast>(
    working_set: &'ast StateWorkingSet<'_>,
    expr: &Expression,
) -> Option<&'ast Block> {
    match &expr.expr {
        Expr::Block(id) | Expr::Closure(id) => {
            let block = working_set.get_block(*id);
            let inner = block.as_ref();
            Some(inner)
        }
        Expr::Keyword(keyword) => block_of(working_set, &keyword.expr),
        _ => None,
    }
}

fn catch_swallows(working_set: &StateWorkingSet<'_>, catch: &Expression) -> bool {
    block_of(working_set, catch).is_some_and(|block| {
        block.pipelines.is_empty() || !calls_in(working_set, block, "exit").is_empty()
    })
}

fn try_swallows(working_set: &StateWorkingSet<'_>, call: &Call) -> bool {
    call.positional_iter()
        .nth(1)
        .is_none_or(|catch| catch_swallows(working_set, catch))
}

fn discoverable_test(analysis: &Analysis<'_>, expr: &Expression) -> bool {
    let expr = match &expr.expr {
        Expr::AttributeBlock(attributes) => attributes.item.as_ref(),
        _ => expr,
    };
    let Expr::Call(call) = &expr.expr else {
        return false;
    };
    if !matches!(
        analysis.working_set.get_decl(call.decl_id).name(),
        "def" | "export def"
    ) {
        return false;
    }
    let offset = call.head.start.saturating_sub(analysis.base);
    let Some(prefix) = analysis.source.get(..offset) else {
        return false;
    };
    if !prefix.is_empty() && !prefix.ends_with('\n') {
        return false;
    }
    let Some(rest) = analysis.source.get(offset..) else {
        return false;
    };
    let Some(name) = rest
        .strip_prefix("def ")
        .or_else(|| rest.strip_prefix("export def "))
    else {
        return false;
    };
    let Some(suffix) = name
        .strip_prefix("test-")
        .or_else(|| name.strip_prefix("test_"))
    else {
        return false;
    };
    suffix
        .chars()
        .next()
        .is_some_and(|ch| ch.is_alphanumeric() || ch == '_' || ch == '-')
}

fn check_no_test_main(analysis: &Analysis<'_>) -> Vec<String> {
    analysis
        .block
        .pipelines
        .iter()
        .flat_map(|pipeline| &pipeline.elements)
        .filter_map(|element| {
            let expr = match &element.expr.expr {
                Expr::AttributeBlock(attributes) => attributes.item.as_ref(),
                _ => &element.expr,
            };
            let Expr::Call(call) = &expr.expr else {
                return None;
            };
            if !matches!(
                analysis.working_set.get_decl(call.decl_id).name(),
                "def" | "export def"
            ) {
                return None;
            }
            let name = call.positional_iter().next()?;
            if !matches!(&name.expr, Expr::String(name) if name == "main") {
                return None;
            }
            let line = line_of(analysis, call.head);
            Some(format!("line {line}: test file defines `main`"))
        })
        .collect()
}

fn check_test_has_discoverable_test(analysis: &Analysis<'_>) -> Vec<String> {
    let found = analysis.block.pipelines.iter().any(|pipeline| {
        pipeline
            .elements
            .iter()
            .any(|element| discoverable_test(analysis, &element.expr))
    });
    if found {
        return vec![];
    }
    vec!["line 1: test file has no discoverable test".to_string()]
}

fn check_no_catch_exit(analysis: &Analysis<'_>) -> Vec<String> {
    let working_set = analysis.working_set;
    calls_in(working_set, analysis.block, "try")
        .into_iter()
        .filter(|call| try_swallows(working_set, call))
        .map(|call| {
            let line = line_of(analysis, call.head);
            format!("line {line}: `try` swallows the error")
        })
        .collect()
}

fn is_exit_code_path(expr: &Expression) -> bool {
    let Expr::FullCellPath(path) = &expr.expr else {
        return false;
    };
    let name = "exit_code".to_string();
    let exit_code = PathMember::test_string(name, false, Casing::Sensitive);
    path.tail.last() == Some(&exit_code)
}

fn is_exit_code_failure(condition: &Expression) -> bool {
    let Expr::BinaryOp(lhs, op, rhs) = &condition.expr else {
        return false;
    };
    matches!(
        op.expr,
        Expr::Operator(Operator::Comparison(Comparison::NotEqual))
    ) && matches!(rhs.expr, Expr::Int(0))
        && is_exit_code_path(lhs)
}

fn starts_with_error_make(working_set: &StateWorkingSet<'_>, block: &Block) -> bool {
    let first = block
        .pipelines
        .first()
        .and_then(|pipeline| pipeline.elements.first());
    first.is_some_and(|element| {
        matches!(
            &element.expr.expr,
            Expr::Call(call) if working_set.get_decl(call.decl_id).name() == "error make"
        )
    })
}

fn only_rethrows(working_set: &StateWorkingSet<'_>, call: &Call) -> bool {
    let condition_fails = call
        .positional_iter()
        .next()
        .is_some_and(is_exit_code_failure);
    let body_rethrows = call
        .positional_iter()
        .nth(1)
        .and_then(|body| block_of(working_set, body))
        .is_some_and(|block| starts_with_error_make(working_set, block));
    condition_fails && body_rethrows
}

fn exit_code_variable(expr: &Expression) -> Option<VarId> {
    if !is_exit_code_path(expr) {
        return None;
    }
    let Expr::FullCellPath(path) = &expr.expr else {
        return None;
    };
    match path.head.expr {
        Expr::Var(variable) if path.tail.len() == 1 => Some(variable),
        _ => None,
    }
}

fn exit_code_exception(expr: &Expression) -> Vec<VarId> {
    let Expr::BinaryOp(lhs, op, rhs) = &expr.expr else {
        return vec![];
    };
    if !matches!(
        op.expr,
        Expr::Operator(Operator::Comparison(Comparison::Equal))
    ) {
        return vec![];
    }
    match (&lhs.expr, &rhs.expr) {
        (_, Expr::Int(code)) if *code != 0 => exit_code_variable(lhs).into_iter().collect(),
        (Expr::Int(code), _) if *code != 0 => exit_code_variable(rhs).into_iter().collect(),
        _ => vec![],
    }
}

fn handled_rethrows_in_block(analysis: &Analysis<'_>, block: &Block) -> Vec<Span> {
    let working_set = analysis.working_set;
    let mut exceptions = HashSet::new();
    let mut handled_rethrows = Vec::new();
    for pipeline in &block.pipelines {
        for element in &pipeline.elements {
            let Expr::Call(call) = &element.expr.expr else {
                continue;
            };
            if working_set.get_decl(call.decl_id).name() != "if" {
                continue;
            }
            let Some(condition) = call.positional_iter().next() else {
                continue;
            };
            if let Expr::BinaryOp(lhs, _, _) = &condition.expr
                && let Some(variable) = exit_code_variable(lhs)
                && only_rethrows(working_set, call)
                && exceptions.contains(&variable)
            {
                handled_rethrows.push(call.head);
            }
            let mut handled = Vec::new();
            condition.flat_map(working_set, &exit_code_exception, &mut handled);
            exceptions.extend(handled);
        }
    }
    handled_rethrows
}

fn handled_rethrows_in_expression(analysis: &Analysis<'_>, expr: &Expression) -> Vec<Span> {
    match expr.expr {
        Expr::Block(id) | Expr::Closure(id) | Expr::Subexpression(id) => {
            let block = analysis.working_set.get_block(id);
            handled_rethrows_in_block(analysis, block)
        }
        _ => vec![],
    }
}

fn check_no_complete_rethrow(analysis: &Analysis<'_>) -> Vec<String> {
    let working_set = analysis.working_set;
    let mut handled = handled_rethrows_in_block(analysis, analysis.block);
    analysis.block.flat_map(
        working_set,
        &|expr| handled_rethrows_in_expression(analysis, expr),
        &mut handled,
    );
    calls_in(working_set, analysis.block, "if")
        .into_iter()
        .filter(|call| only_rethrows(working_set, call) && !handled.contains(&call.head))
        .map(|call| {
            let line = line_of(analysis, call.head);
            format!("line {line}: `exit_code != 0` only rethrows")
        })
        .collect()
}

fn check_no_error_make(analysis: &Analysis<'_>) -> Vec<String> {
    calls_in(analysis.working_set, analysis.block, "error make")
        .into_iter()
        .map(|call| {
            let line = line_of(analysis, call.head);
            format!("line {line}: `error make` call")
        })
        .collect()
}

fn check_no_ignore_errors(analysis: &Analysis<'_>) -> Vec<String> {
    calls_in(analysis.working_set, analysis.block, "do")
        .into_iter()
        .filter(|call| call.get_named_arg("ignore-errors").is_some())
        .map(|call| {
            let line = line_of(analysis, call.head);
            format!("line {line}: `do --ignore-errors` swallows the error")
        })
        .collect()
}

fn check_no_reduce(analysis: &Analysis<'_>) -> Vec<String> {
    calls_in(analysis.working_set, analysis.block, "reduce")
        .into_iter()
        .map(|call| {
            let line = line_of(analysis, call.head);
            format!("line {line}: `reduce` hides state in an accumulator")
        })
        .collect()
}

struct External {
    args: Vec<String>,
    name: String,
    span: Span,
}

fn text_of(working_set: &StateWorkingSet<'_>, span: Span) -> String {
    let contents = working_set.get_span_contents(span);
    String::from_utf8_lossy(contents).into_owned()
}

fn external_of(working_set: &StateWorkingSet<'_>, expr: &Expression) -> Vec<External> {
    let Expr::ExternalCall(head, args) = &expr.expr else {
        return vec![];
    };
    let head_text = match &head.expr {
        Expr::String(name) => name.clone(),
        _ => text_of(working_set, head.span),
    };
    let name = head_text.trim_start_matches('^').to_string();
    let arg_texts = args
        .iter()
        .map(|arg| match arg {
            ExternalArgument::Regular(value) | ExternalArgument::Spread(value) => {
                text_of(working_set, value.span)
            }
        })
        .collect();
    vec![External {
        args: arg_texts,
        name,
        span: expr.span,
    }]
}

fn externals_in(working_set: &StateWorkingSet<'_>, block: &Block) -> Vec<External> {
    let mut found = Vec::new();
    block.flat_map(
        working_set,
        &|expr| external_of(working_set, expr),
        &mut found,
    );
    found
}

fn check_no_config_file(analysis: &Analysis<'_>) -> Vec<String> {
    externals_in(analysis.working_set, analysis.block)
        .into_iter()
        .filter(|external| {
            external.name == "nu" && external.args.iter().any(|arg| arg == "--no-config-file")
        })
        .map(|external| {
            let line = line_of(analysis, external.span);
            format!("line {line}: `nu --no-config-file` is unnecessary")
        })
        .collect()
}

fn check_no_curl(analysis: &Analysis<'_>) -> Vec<String> {
    externals_in(analysis.working_set, analysis.block)
        .into_iter()
        .filter(|external| {
            Path::new(&external.name)
                .file_name()
                .is_some_and(|name| name == "curl")
        })
        .map(|external| {
            let line = line_of(analysis, external.span);
            format!("line {line}: `curl` bypasses Nushell's built-in `http` commands")
        })
        .collect()
}

fn is_print_to_stderr(external: &External) -> bool {
    external.name == "print"
        && external
            .args
            .iter()
            .any(|arg| arg == "--stderr" || arg == "-e")
}

fn check_no_print_stderr(analysis: &Analysis<'_>) -> Vec<String> {
    externals_in(analysis.working_set, analysis.block)
        .into_iter()
        .filter(is_print_to_stderr)
        .map(|external| {
            let line = line_of(analysis, external.span);
            format!("line {line}: `print --stderr` bypasses logging")
        })
        .collect()
}

fn external_calls_in(working_set: &StateWorkingSet<'_>, block: &Block) -> Vec<External> {
    externals_in(working_set, block)
        .into_iter()
        .filter(|external| external.name != "print")
        .collect()
}

fn local_function_blocks(working_set: &StateWorkingSet<'_>, block: &Block) -> Vec<BlockId> {
    let mut found = Vec::new();
    block.flat_map(
        working_set,
        &|expr| match &expr.expr {
            Expr::Call(call) => working_set
                .get_decl(call.decl_id)
                .block_id()
                .into_iter()
                .collect(),
            _ => vec![],
        },
        &mut found,
    );
    found
}

fn reaches_external(
    working_set: &StateWorkingSet<'_>,
    block: &Block,
    visited: &mut HashSet<BlockId>,
) -> bool {
    if !external_calls_in(working_set, block).is_empty() {
        return true;
    }
    let unvisited: Vec<BlockId> = local_function_blocks(working_set, block)
        .into_iter()
        .filter(|id| visited.insert(*id))
        .collect();
    unvisited.into_iter().any(|id| {
        let callee = working_set.get_block(id);
        reaches_external(working_set, callee, visited)
    })
}

fn closure_runs_external(working_set: &StateWorkingSet<'_>, call: &Call) -> bool {
    call.positional_iter()
        .filter_map(|arg| block_of(working_set, arg))
        .any(|block| {
            let mut visited = HashSet::new();
            reaches_external(working_set, block, &mut visited)
        })
}

fn check_no_external_in_each(analysis: &Analysis<'_>) -> Vec<String> {
    let working_set = analysis.working_set;
    ["each", "par-each", "items"]
        .into_iter()
        .flat_map(|name| calls_in(working_set, analysis.block, name))
        .filter(|call| closure_runs_external(working_set, call))
        .map(|call| {
            let line = line_of(analysis, call.head);
            let name = working_set.get_decl(call.decl_id).name();
            format!("line {line}: external command runs inside `{name}`")
        })
        .collect()
}

fn engine_state_for(path: &str, working_directory: Option<&Path>) -> Result<EngineState, AppError> {
    let absolute = std::path::absolute(path).map_err(|err| {
        let file = path.to_string();
        types::read_error(file, &err)
    })?;
    let directory = absolute
        .parent()
        .map(|parent| parent.to_string_lossy().into_owned())
        .ok_or_else(|| AppError::Read {
            file: path.to_string(),
            message: "file has no parent directory".to_string(),
            kind: std::io::ErrorKind::InvalidInput,
        })?;
    let language_commands = create_default_context();
    let shell_commands = add_shell_command_context(language_commands);
    let mut engine_state = add_extra_command_context(shell_commands);
    load_standard_library(&mut engine_state).map_err(|err| AppError::Parse {
        file: path.to_string(),
        message: err.to_string(),
    })?;
    engine_state.file = Some(absolute);
    let span = Span::unknown();
    for name in ["PWD", "FILE_PWD"] {
        let location = match (name, working_directory) {
            ("PWD", Some(cwd)) => cwd.to_string_lossy().into_owned(),
            _ => directory.clone(),
        };
        let value = Value::string(location, span);
        let key = name.to_string();
        engine_state.add_env_var(key, value);
    }
    Ok(engine_state)
}

fn with_analysis<T>(
    path: &str,
    source: &str,
    run: impl FnOnce(&Analysis<'_>) -> T,
) -> Result<T, AppError> {
    with_analysis_in(path, source, None, run)
}

fn with_analysis_in<T>(
    path: &str,
    source: &str,
    working_directory: Option<&Path>,
    run: impl FnOnce(&Analysis<'_>) -> T,
) -> Result<T, AppError> {
    let engine_state = engine_state_for(path, working_directory)?;
    let mut working_set = StateWorkingSet::new(&engine_state);
    let base = working_set.next_span_start();
    let contents = source.as_bytes();
    let file = Some(path);
    let block = parse(&mut working_set, file, contents, false);
    if !working_set.parse_errors.is_empty() {
        let message = working_set
            .parse_errors
            .iter()
            .map(|err| {
                let span = err.span();
                let line = line_in(source, base, span);
                let offset = span.start.saturating_sub(base);
                let column = source.get(..offset).map_or(1, |head| {
                    let last_line = head.rsplit('\n').next().map_or(head, |text| text);
                    last_line.chars().count() + 1
                });
                let code = miette::Diagnostic::code(err);
                match code {
                    Some(code) => format!("line {line}, column {column}: {code}"),
                    None => format!("line {line}, column {column}: Nushell parser rejected input"),
                }
            })
            .collect::<Vec<_>>()
            .join("; ");
        return Err(AppError::Parse {
            file: path.to_string(),
            message,
        });
    }
    let analysis = Analysis {
        base,
        block: block.as_ref(),
        source,
        working_set: &working_set,
    };
    let result = run(&analysis);
    Ok(result)
}

struct ParsedNu {
    directory: Option<std::path::PathBuf>,
    recipe: Option<String>,
    path: String,
    source: String,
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

fn read(paths: Vec<String>) -> (Vec<ParsedNu>, Vec<AppError>) {
    let mut parsed = Vec::new();
    let mut errors = Vec::new();

    for path in paths {
        let is_nu = if Path::new(&path).extension().is_some_and(|ext| ext == "nu") {
            true
        } else {
            match has_shebang(&path, "nu") {
                Ok(found) => found,
                Err(err) => {
                    let error = types::read_error(path, &err);
                    errors.push(error);
                    continue;
                }
            }
        };
        if !is_nu {
            continue;
        }
        match fs::read_to_string(&path) {
            Ok(source) => parsed.push(ParsedNu {
                path,
                source,
                recipe: None,
                directory: None,
            }),
            Err(err) => {
                let error = crate::types::read_error(path, &err);
                errors.push(error);
            }
        }
    }

    (parsed, errors)
}

fn is_exempt(rule: &Rule, path: &str) -> bool {
    let file_name = Path::new(path).file_name().and_then(|name| name.to_str());
    EXEMPT_FILES
        .iter()
        .filter(|(name, _)| *name == rule.name)
        .any(|(_, files)| file_name.is_some_and(|file| files.contains(&file)))
}

fn violations_of(path: &str, analysis: &Analysis<'_>) -> Vec<Violation> {
    RULES
        .iter()
        .filter(|rule| !is_exempt(rule, path))
        .filter(|rule| {
            !matches!(rule.name, "no-undiscovered-tests" | "no-test-main")
                || path.ends_with(".test.nu")
        })
        .filter_map(|rule| {
            let errors = (rule.check)(analysis);
            if errors.is_empty() {
                return None;
            }
            Some(Violation {
                errors,
                file: path.to_string(),
                hint: rule.hint.map(String::from),
                rule: rule.name.to_string(),
            })
        })
        .collect()
}

fn source_error(file: &ParsedNu, error: AppError) -> AppError {
    match error {
        AppError::Parse {
            file: path,
            message,
        } => match &file.recipe {
            Some(recipe) => AppError::Recipe {
                file: file.path.clone(),
                recipe: recipe.clone(),
                message,
            },
            None => AppError::Parse {
                file: path,
                message,
            },
        },
        other => other,
    }
}

fn run_rules(files: &[ParsedNu]) -> CheckResult {
    let mut violations = Vec::new();
    let mut diagnostics = Vec::new();
    let mut checked = HashSet::new();

    for file in files {
        let analysis_path = match &file.directory {
            Some(directory) => directory
                .join("__slop_just_temporary_script__/recipe.nu")
                .to_string_lossy()
                .into_owned(),
            None => file.path.clone(),
        };
        let rules = |analysis: &Analysis<'_>| {
            let findings = violations_of(&file.path, analysis);
            let Some(recipe) = &file.recipe else {
                return findings;
            };
            findings
                .into_iter()
                .map(|violation| Violation {
                    errors: violation
                        .errors
                        .iter()
                        .map(|error| format!("recipe `{recipe}`, {error}"))
                        .collect(),
                    ..violation
                })
                .collect()
        };
        let analyzed = match file.directory.as_deref() {
            Some(directory) => {
                let working_directory = Some(directory);
                with_analysis_in(&analysis_path, &file.source, working_directory, rules)
            }
            None => with_analysis(&analysis_path, &file.source, rules),
        };
        match analyzed {
            Ok(found) => {
                violations.extend(found);
                checked.insert(&file.path);
            }
            Err(err) => {
                let diagnostic = source_error(file, err);
                diagnostics.push(diagnostic);
            }
        }
    }

    let (errors, skipped) =
        types::partition_analysis_errors(diagnostics, "nushell", AnalysisCategory::ParseError);
    CheckResult {
        errors,
        skipped,
        file_count: checked.len(),
        violations,
    }
}

pub fn check() -> CheckResult {
    let (paths, mut errors) = find(PATTERNS, EXCLUDES);
    let (mut files, read_errors) = read(paths);
    errors.extend(read_errors);
    let (recipes, recipe_errors) = just::nushell_sources();
    let (just_errors, just_failures) = types::partition_analysis_errors(
        recipe_errors,
        "just",
        AnalysisCategory::UnsupportedStaticAnalysis,
    );
    errors.extend(just_errors);
    let recipe_files = recipes.into_iter().map(|recipe| ParsedNu {
        path: recipe.path,
        recipe: Some(recipe.name),
        source: recipe.source,
        directory: Some(recipe.directory),
    });
    files.extend(recipe_files);
    let mut result = run_rules(&files);
    result.errors.extend(errors);
    result.skipped.extend(just_failures);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_fixture(name: &str, check: fn(&Analysis<'_>) -> Vec<String>) -> Vec<String> {
        let path = format!("tests/fixtures/nu/{name}.nu");
        let source = fs::read_to_string(&path).expect("fixture should exist");
        with_analysis(&path, &source, check).expect("fixture should parse")
    }

    #[test]
    fn no_complete_rethrow_detects_violation() {
        let errors = run_fixture("no-complete-rethrow", check_no_complete_rethrow);
        assert_eq!(errors.len(), 2);
    }

    #[test]
    fn no_complete_rethrow_allows_valid() {
        let errors = run_fixture("valid-no-complete-rethrow", check_no_complete_rethrow);
        assert_eq!(errors, Vec::<String>::new());
    }

    #[test]
    fn no_catch_exit_detects_violation() {
        let errors = run_fixture("no-catch-exit", check_no_catch_exit);
        assert_eq!(errors.len(), 3);
    }

    #[test]
    fn no_catch_exit_allows_valid() {
        let errors = run_fixture("valid-no-catch-exit", check_no_catch_exit);
        assert_eq!(errors, Vec::<String>::new());
    }

    #[test]
    fn no_config_file_detects_violation() {
        let errors = run_fixture("no-config-file", check_no_config_file);
        assert_eq!(errors.len(), 3);
    }

    #[test]
    fn no_config_file_allows_valid() {
        let errors = run_fixture("valid-no-config-file", check_no_config_file);
        assert_eq!(errors, Vec::<String>::new());
    }

    #[test]
    fn reads_extensionless_nushell_scripts() {
        let path = "tests/fixtures/nu/shebang-curl".to_string();
        let (files, errors) = read(vec![path.clone()]);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(files.len(), 1);
        let result = run_rules(&files);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert!(result.skipped.is_empty(), "{:?}", result.skipped);
        assert_eq!(result.violations.len(), 1);
        let violation = result
            .violations
            .first()
            .expect("curl violation should exist");
        assert_eq!(violation.rule, "no-curl");
        assert_eq!(violation.file, path);
        let diagnostic = violation.errors.first().expect("diagnostic should exist");
        assert!(diagnostic.starts_with("line 2:"));
    }

    #[test]
    fn ignores_non_nushell_files() {
        let (files, errors) = read(vec!["tests/fixtures/just/nushell-rules.just".to_string()]);
        assert!(errors.is_empty(), "{errors:?}");
        assert!(files.is_empty());
    }

    #[test]
    fn no_curl_detects_violation() {
        let errors = run_fixture("no-curl", check_no_curl);
        assert_eq!(errors.len(), 7);
    }

    #[test]
    fn no_curl_allows_valid() {
        let errors = run_fixture("valid-no-curl", check_no_curl);
        assert_eq!(errors, Vec::<String>::new());
    }

    #[test]
    fn no_error_make_detects_violation() {
        let errors = run_fixture("no-error-make", check_no_error_make);
        assert_eq!(errors.len(), 2);
    }

    #[test]
    fn no_error_make_allows_valid() {
        let errors = run_fixture("valid-no-error-make", check_no_error_make);
        assert_eq!(errors, Vec::<String>::new());
    }

    #[test]
    fn no_ignore_errors_detects_violation() {
        let errors = run_fixture("no-ignore-errors", check_no_ignore_errors);
        assert_eq!(errors.len(), 2);
    }

    #[test]
    fn no_ignore_errors_allows_valid() {
        let errors = run_fixture("valid-no-ignore-errors", check_no_ignore_errors);
        assert_eq!(errors, Vec::<String>::new());
    }

    fn violated_rules_as(fixture: &str, path: &str) -> Vec<String> {
        let fixture_path = format!("tests/fixtures/nu/{fixture}.nu");
        let source = fs::read_to_string(&fixture_path).expect("fixture should exist");
        let violations = with_analysis(&fixture_path, &source, |analysis| {
            violations_of(path, analysis)
        })
        .expect("fixture should parse");
        violations
            .into_iter()
            .map(|violation| violation.rule)
            .collect()
    }

    #[test]
    fn no_print_stderr_allows_log_nu() {
        let rules = violated_rules_as("no-print-stderr", "scripts/lib/log.nu");
        assert!(!rules.contains(&"no-print-stderr".to_string()));
    }

    #[test]
    fn no_print_stderr_allows_sandbox_nu() {
        let rules = violated_rules_as("no-print-stderr", "scripts/sandbox.nu");
        assert!(!rules.contains(&"no-print-stderr".to_string()));
    }

    #[test]
    fn no_print_stderr_flags_other_files() {
        let rules = violated_rules_as("no-print-stderr", "scripts/build.nu");
        assert!(rules.contains(&"no-print-stderr".to_string()));
    }

    #[test]
    fn no_print_stderr_detects_violation() {
        let errors = run_fixture("no-print-stderr", check_no_print_stderr);
        assert_eq!(errors.len(), 3);
    }

    #[test]
    fn no_print_stderr_allows_valid() {
        let errors = run_fixture("valid-no-print-stderr", check_no_print_stderr);
        assert_eq!(errors, Vec::<String>::new());
    }

    #[test]
    fn no_reduce_detects_violation() {
        let errors = run_fixture("no-reduce", check_no_reduce);
        assert_eq!(errors.len(), 2);
    }

    #[test]
    fn no_reduce_allows_valid() {
        let errors = run_fixture("valid-no-reduce", check_no_reduce);
        assert_eq!(errors, Vec::<String>::new());
    }

    #[test]
    fn no_external_in_each_detects_violation() {
        let errors = run_fixture("no-external-in-each", check_no_external_in_each);
        assert_eq!(errors.len(), 6);
    }

    #[test]
    fn no_external_in_each_allows_valid() {
        let errors = run_fixture("valid-no-external-in-each", check_no_external_in_each);
        assert_eq!(errors, Vec::<String>::new());
    }
}
