use std::fs;

use markdown::mdast;

use crate::files;
use crate::types::{AppError, CheckResult, Violation};

const MAX_ITEM_WORDS: usize = 25;
const MAX_PARAGRAPH_WORDS: usize = 60;
const MAX_PARAGRAPH_SENTENCES: usize = 3;
const INLINE_CODE: char = '\u{fffc}';

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("Markdown parser rejected input at {location}")]
    Parse { location: String },
}

struct Paragraph<'ast> {
    node: &'ast mdast::Node,
    prose: String,
    line: usize,
}

struct Item<'ast> {
    node: &'ast mdast::Node,
    paragraphs: Vec<Paragraph<'ast>>,
    line: usize,
}

#[derive(Default)]
struct Document<'ast> {
    paragraphs: Vec<Paragraph<'ast>>,
    items: Vec<Item<'ast>>,
}

struct Rule {
    name: &'static str,
    hint: &'static str,
    check: fn(&str, &Document<'_>) -> Vec<String>,
}

const RULES: &[Rule] = &[
    Rule {
        name: "no-list-semicolon",
        hint: "Split the item into separate list items.",
        check: list_semicolons,
    },
    Rule {
        name: "one-sentence-per-list-item",
        hint: "Give each sentence its own list item.",
        check: list_sentences,
    },
    Rule {
        name: "just-recipe-first",
        hint: "Start the item with the `just` command. Put the explanation after it.",
        check: buried_recipes,
    },
    Rule {
        name: "max-list-item-words",
        hint: "Shorten the item or split it into separate items.",
        check: long_items,
    },
    Rule {
        name: "max-paragraph-length",
        hint: "Shorten the paragraph or split it into shorter paragraphs.",
        check: long_paragraphs,
    },
    Rule {
        name: "no-middle-dot",
        hint: "Use separate list items for separate points. Remove the middle dot.",
        check: middle_dots,
    },
];

fn children(node: &mdast::Node) -> &[mdast::Node] {
    match node.children() {
        Some(children) => children,
        None => &[],
    }
}

fn inline_prose(node: &mdast::Node, prose: &mut String) {
    match node {
        mdast::Node::Text(text) => prose.push_str(&text.value),
        mdast::Node::Break(_) => prose.push(' '),
        mdast::Node::InlineCode(_) => prose.push(INLINE_CODE),
        mdast::Node::Link(link) if matches!(link.children.as_slice(), [mdast::Node::Text(text)] if text.value == link.url) =>
            {}
        _ => children(node)
            .iter()
            .for_each(|child| inline_prose(child, prose)),
    }
}

fn paragraph(node: &mdast::Node) -> Option<Paragraph<'_>> {
    let position = node.position()?;
    let mut prose = String::new();
    inline_prose(node, &mut prose);
    Some(Paragraph {
        node,
        prose,
        line: position.start.line,
    })
}

fn collect_item_paragraphs<'ast>(node: &'ast mdast::Node, paragraphs: &mut Vec<Paragraph<'ast>>) {
    match node {
        mdast::Node::List(_) => (),
        mdast::Node::Paragraph(_) => {
            let parsed = paragraph(node);
            paragraphs.extend(parsed);
        }
        _ => children(node)
            .iter()
            .for_each(|child| collect_item_paragraphs(child, paragraphs)),
    }
}

fn collect_blocks<'ast>(node: &'ast mdast::Node, inside_item: bool, document: &mut Document<'ast>) {
    match node {
        mdast::Node::ListItem(_) => {
            if let Some(position) = node.position() {
                let mut paragraphs = Vec::new();
                collect_item_paragraphs(node, &mut paragraphs);
                document.items.push(Item {
                    node,
                    paragraphs,
                    line: position.start.line,
                });
            }
            for child in children(node) {
                collect_blocks(child, true, document);
            }
        }
        mdast::Node::Paragraph(_) if !inside_item => {
            let parsed = paragraph(node);
            document.paragraphs.extend(parsed);
        }
        _ => children(node)
            .iter()
            .for_each(|child| collect_blocks(child, inside_item, document)),
    }
}

fn word_count(prose: &str) -> usize {
    prose
        .split_whitespace()
        .filter(|word| word.chars().any(char::is_alphanumeric))
        .count()
}

fn abbreviation(word: &str) -> bool {
    let lower = word.to_ascii_lowercase();
    let mut chars = word.chars();
    matches!(
        lower.as_str(),
        "e.g" | "i.e" | "etc" | "vs" | "mr" | "mrs" | "ms" | "dr" | "prof" | "sr" | "jr" | "st"
    ) || (matches!(chars.next(), Some('A'..='H' | 'J'..='Z')) && chars.next().is_none())
        || (word.contains('.') && word.split('.').all(|part| part.len() == 1))
}

fn sentence_ending(word: &str) -> bool {
    let word = word.trim_end_matches(['\'', '"', '\u{2019}', '\u{201d}', ')', ']', '}']);
    if word.ends_with(['!', '?', '\u{2026}']) {
        return true;
    }
    let Some(stem) = word.strip_suffix('.') else {
        return false;
    };
    let stem = stem.trim_start_matches(['\'', '"', '\u{2018}', '\u{201c}', '(', '[', '{']);
    !abbreviation(stem)
}

fn sentence_count(prose: &str) -> usize {
    let mut count = 0;
    let mut has_content = false;
    for word in prose.split_whitespace() {
        has_content |= word
            .chars()
            .any(|ch| ch.is_alphanumeric() || ch == INLINE_CODE);
        if has_content && sentence_ending(word) {
            count += 1;
            has_content = false;
        }
    }
    count + usize::from(has_content)
}

fn list_semicolons(_: &str, document: &Document<'_>) -> Vec<String> {
    document
        .items
        .iter()
        .flat_map(|item| &item.paragraphs)
        .filter(|paragraph| paragraph.prose.contains(';'))
        .map(|paragraph| format!("line {}: semicolon in list prose", paragraph.line))
        .collect()
}

fn list_sentences(_: &str, document: &Document<'_>) -> Vec<String> {
    document
        .items
        .iter()
        .filter_map(|item| {
            let count: usize = item
                .paragraphs
                .iter()
                .map(|paragraph| sentence_count(&paragraph.prose))
                .sum();
            (count > 1).then(|| format!("line {}: {count} sentences in one list item", item.line))
        })
        .collect()
}

fn is_recipe(node: &mdast::Node) -> bool {
    let mdast::Node::InlineCode(code) = node else {
        return false;
    };
    let mut words = code.value.split_whitespace();
    if words.next() != Some("just") {
        return false;
    }
    words.next().is_some_and(|name| {
        name.split("::").all(|part| {
            part.starts_with(|ch: char| ch.is_alphanumeric() || ch == '_')
                && part
                    .chars()
                    .all(|ch| ch.is_alphanumeric() || ch == '_' || ch == '-')
        })
    })
}

fn find_recipe(node: &mdast::Node) -> Option<&mdast::Node> {
    if is_recipe(node) {
        return Some(node);
    }
    children(node).iter().find_map(find_recipe)
}

fn buried_recipes(_: &str, document: &Document<'_>) -> Vec<String> {
    document
        .items
        .iter()
        .filter_map(|item| {
            if let Some(first @ mdast::Node::Paragraph(_)) = children(item.node).first()
                && children(first).first().is_some_and(is_recipe)
            {
                return None;
            }
            let recipe = item
                .paragraphs
                .iter()
                .find_map(|paragraph| find_recipe(paragraph.node))?;
            let position = recipe.position()?;
            Some(format!("line {}: buried Just recipe", position.start.line))
        })
        .collect()
}

fn long_items(_: &str, document: &Document<'_>) -> Vec<String> {
    document
        .items
        .iter()
        .filter_map(|item| {
            let words: usize = item
                .paragraphs
                .iter()
                .map(|paragraph| word_count(&paragraph.prose))
                .sum();
            (words > MAX_ITEM_WORDS).then(|| {
                format!(
                    "line {}: {words} prose words in one list item (max {MAX_ITEM_WORDS})",
                    item.line
                )
            })
        })
        .collect()
}

fn long_paragraphs(_: &str, document: &Document<'_>) -> Vec<String> {
    document
        .paragraphs
        .iter()
        .filter_map(|paragraph| {
            let words = word_count(&paragraph.prose);
            let sentences = sentence_count(&paragraph.prose);
            (words > MAX_PARAGRAPH_WORDS || sentences > MAX_PARAGRAPH_SENTENCES).then(|| {
                format!(
                    "line {}: prose words {words}/{MAX_PARAGRAPH_WORDS}, sentences {sentences}/{MAX_PARAGRAPH_SENTENCES}",
                    paragraph.line
                )
            })
        })
        .collect()
}

fn middle_dots(source: &str, _: &Document<'_>) -> Vec<String> {
    source
        .split('\n')
        .flat_map(|line| line.trim_end_matches('\r').split('\r'))
        .enumerate()
        .filter(|(_, line)| line.contains('\u{b7}'))
        .map(|(index, _)| format!("line {}: middle dot (U+00B7)", index + 1))
        .collect()
}

fn parse(source: &str) -> Result<mdast::Node, Error> {
    let options = markdown::ParseOptions::gfm();
    match markdown::to_mdast(source, &options) {
        Ok(ast) => Ok(ast),
        Err(error) => Err(Error::Parse {
            location: match error.place {
                Some(place) => place.to_string(),
                None => "unknown location".to_owned(),
            },
        }),
    }
}

fn run_rules(path: &str, source: &str) -> Result<Vec<Violation>, Error> {
    let ast = parse(source)?;
    let mut document = Document::default();
    collect_blocks(&ast, false, &mut document);
    let violations = RULES
        .iter()
        .filter_map(|rule| {
            let errors = (rule.check)(source, &document);
            if errors.is_empty() {
                return None;
            }
            let hint = rule.hint.to_owned();
            Some(Violation {
                errors,
                file: path.to_owned(),
                hint: Some(hint),
                rule: rule.name.to_owned(),
            })
        })
        .collect();
    Ok(violations)
}

pub fn check() -> CheckResult {
    let mut result = CheckResult {
        errors: Vec::new(),
        file_count: 0,
        violations: Vec::new(),
        skipped: Vec::new(),
    };
    let paths = match files::find_files(&["*.md"], &[]) {
        Ok(paths) => paths,
        Err(error) => {
            result.errors.push(AppError::Glob {
                pattern: "*.md".to_owned(),
                message: error.to_string(),
            });
            return result;
        }
    };
    for path in paths {
        let source = match fs::read_to_string(&path) {
            Ok(source) => source,
            Err(error) => {
                let error = crate::types::read_error(path, &error);
                result.errors.push(error);
                continue;
            }
        };
        match run_rules(&path, &source) {
            Ok(violations) => {
                result.file_count += 1;
                result.violations.extend(violations);
            }
            Err(error) => result.errors.push(AppError::Parse {
                file: path,
                message: error.to_string(),
            }),
        }
    }
    result
}
