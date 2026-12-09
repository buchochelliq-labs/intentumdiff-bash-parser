//! Bash/Shell parser plugin — full-parse mode.
//!
//! Handles `.sh`, `.bash`, `.zsh` files and shebangs.
//! The plugin parses source with Tree-sitter inside Rust/Wasm.

use intentumdiff_plugin_sdk::{
    cst::CstNode,
    hash::structural_hash_with_memo,
    tree::{SemanticNode, SemanticNodeBuilder},
};

wit_bindgen::generate!({
    path: "wit/plugin.wit",
    world: "parser-plugin",
});

use crate::exports::intentdiff::plugin::parser::ExamplePair;
use crate::exports::intentdiff::plugin::parser::Guest;
use crate::exports::intentdiff::plugin::parser::LanguageInfoRecord;
use crate::exports::intentdiff::plugin::parser::ParserMode;

const PLUGIN_METADATA: &str = include_str!("../plugin_metadata.info");

fn language_info_for(ids: Vec<String>) -> Vec<LanguageInfoRecord> {
    let metadata = intentumdiff_plugin_sdk::metadata::parse_plugin_metadata(PLUGIN_METADATA);
    ids.into_iter()
        .map(|language_id| {
            let info = metadata.language_or_default(&language_id);
            LanguageInfoRecord {
                language_id: info.language_id,
                language_name: info.language_name,
                language_short_name: info.language_short_name,
                monaco_language: info.monaco_language,
                default_filename: info.default_filename,
                language_file_extensions: info.language_file_extensions,
                author: metadata.author().to_string(),
                plugin_version: metadata.plugin_version().to_string(),
                last_updated: metadata.last_updated().to_string(),
            }
        })
        .collect()
}
struct BashParser;

const TRIVIA: &[&str] = &["comment", "whitespace"];

const SEMANTIC_TYPES: &[&str] = &[
    // Root
    "program",
    // Definitions
    "function_definition",
    // Statements
    "command",
    "variable_assignment",
    "if_statement",
    "elif_clause",
    "else_clause",
    "for_statement",
    "c_style_for_statement",
    "while_statement",
    "until_statement",
    "case_statement",
    "case_item",
    "subshell",
    "compound_statement",
    "pipeline",
    "list",
    "redirected_statement",
    "heredoc_redirect",
    // Keywords / builtins
    "declaration_command",
    "unset_command",
    "test_command",
    // `[ $a -eq 1 ]` / `[ -f x ]`: the comparison or file-test operator is a NAMED leaf, so
    // it must be semantic to survive projection. Unlike anonymous symbol operators (`==`,
    // `<`), core cannot recover word-shaped tokens like `-eq`/`-ne` from source gaps, and
    // without this leaf an `-eq` -> `-ne` edit was certified style-only (issue #4).
    "test_operator",
    "negated_command",
    "command_substitution",
    "process_substitution",
    // Expressions
    "arithmetic_expansion",
    "string",
    "raw_string",
    "word",
    "simple_expansion",
    "expansion",
    "number",
    "concatenation",
];

fn is_semantic(node_type: &str) -> bool {
    SEMANTIC_TYPES.contains(&node_type)
}

fn label_for(node: &CstNode) -> String {
    if node.is_leaf() {
        return node.text_or_empty().to_string();
    }
    // Literal containers label with their captured source text (SDK-shared, issue #47).
    if let Some(label) = intentumdiff_plugin_sdk::ts_convert::literal_label(node) {
        return label;
    }
    match node.node_type.as_str() {
        "function_definition" => {
            for child in &node.children {
                if child.node_type == "word" || child.node_type == "name" {
                    return child.text_or_empty().to_string();
                }
            }
        }
        "variable_assignment" => {
            for child in &node.children {
                if child.node_type == "variable_name" || child.node_type == "word" {
                    return child.text_or_empty().to_string();
                }
            }
        }
        "command" => {
            // First word is the command name
            for child in &node.children {
                if child.node_type == "word" {
                    return child.text_or_empty().to_string();
                }
            }
        }
        _ => {}
    }
    for child in &node.children {
        if child.node_type == "word" || child.node_type == "name" {
            return child.text_or_empty().to_string();
        }
    }
    node.node_type.clone()
}

fn is_class_like(_node_type: &str) -> bool {
    false // Bash has no classes
}

fn is_method_like(node_type: &str) -> bool {
    node_type == "function_definition"
}

fn convert(
    node: &CstNode,
    id_prefix: &str,
    parent_class: Option<&str>,
    memo: &mut std::collections::HashMap<usize, String>,
) -> Option<SemanticNode> {
    // Bash has no class-like scopes; parent_class threads but is never set.
    convert_semantic_classed(
        node,
        id_prefix,
        parent_class,
        memo,
        &|_| false,
        &is_semantic,
        &|_| false,
        &is_method_like,
        &label_for,
    )
}



use intentumdiff_plugin_sdk::ts_convert::{convert_semantic_classed, node_to_cst};

/// Deepest tree-sitter tree the recursive CST conversion will walk. Some inputs nest one
/// level per character or line (`[[[[`, `((((`), and a few thousand levels overflow the
/// stack, which in the Wasm sandbox is a trap rather than an error. Real files nest far less.
const MAX_TREE_DEPTH: usize = 256;

/// Deepest JSON nesting the host reads back from a plugin (serde_json's default recursion
/// limit). A deeper tree is reported as an error envelope instead of output the host rejects.
const MAX_OUTPUT_JSON_DEPTH: usize = 128;

fn error_envelope(message: &str) -> String {
    serde_json::json!({ "error": message }).to_string()
}

/// Depth of the tree-sitter tree, measured without recursion.
fn tree_depth(root: tree_sitter::Node<'_>) -> usize {
    let mut cursor = root.walk();
    let (mut depth, mut max) = (1usize, 1usize);
    loop {
        if cursor.goto_first_child() {
            depth += 1;
            max = max.max(depth);
            continue;
        }
        loop {
            if cursor.goto_next_sibling() {
                break;
            }
            if !cursor.goto_parent() {
                return max;
            }
            depth -= 1;
        }
    }
}

/// Nesting depth of serialised JSON (strings skipped).
fn json_depth(text: &str) -> usize {
    let (mut depth, mut max, mut in_string, mut escaped) = (0usize, 0usize, false, false);
    for byte in text.bytes() {
        if in_string {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
        } else {
            match byte {
                b'"' => in_string = true,
                b'[' | b'{' => {
                    depth += 1;
                    max = max.max(depth);
                }
                b']' | b'}' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    max
}

fn bounded_output(json: String) -> String {
    let depth = json_depth(&json);
    if depth > MAX_OUTPUT_JSON_DEPTH {
        return error_envelope(&format!(
            "Bash semantic tree nests {depth} JSON levels deep (limit {MAX_OUTPUT_JSON_DEPTH})"
        ));
    }
    json
}

fn parse_source(source: &str) -> Result<CstNode, String> {
    let mut parser = tree_sitter::Parser::new();
    let lang = tree_sitter_bash::LANGUAGE.into();
    parser
        .set_language(&lang)
        .map_err(|_| "Failed to load bash grammar".to_string())?;
    let tree = parser
        .parse(source, None)
        .ok_or_else(|| "Parse failed".to_string())?;
    let depth = tree_depth(tree.root_node());
    if depth > MAX_TREE_DEPTH {
        return Err(format!("Bash syntax tree nests {depth} levels deep (limit {MAX_TREE_DEPTH})"));
    }
    Ok(node_to_cst(tree.root_node(), source.as_bytes()))
}

fn process_impl(source: &str) -> String {
    let root: CstNode = match parse_source(source) {
        Ok(n) => n,
        Err(e) => return error_envelope(&e),
    };
    let mut memo: std::collections::HashMap<usize, String> = std::collections::HashMap::new();
    let sem = match convert(&root, "0", None, &mut memo) {
        Some(n) => n,
        None => return r#"{"error":"Empty semantic tree"}"#.to_string(),
    };
    match serde_json::to_string(&sem) {
        Ok(s) => bounded_output(s),
        Err(e) => format!(r#"{{"error":"Serialisation error: {}"}}"#, e),
    }
}

impl Guest for BashParser {
    fn get_parser_mode() -> ParserMode {
        ParserMode::FullParse
    }
    fn grammar_id() -> String {
        "bash".to_string()
    }
    fn detect_language(filename: String, content: String) -> String {
        let lower = filename.to_lowercase();
        if lower.ends_with(".sh")
            || lower.ends_with(".bash")
            || lower.ends_with(".zsh")
            || lower.ends_with(".ksh")
        {
            return "bash".to_string();
        }
        // Detect shebang on first line
        if content.starts_with("#!/bin/bash")
            || content.starts_with("#!/usr/bin/env bash")
            || content.starts_with("#!/bin/sh")
            || content.starts_with("#!/usr/bin/env sh")
        {
            return "bash".to_string();
        }
        String::new()
    }
    fn preprocess_source(source: String) -> String {
        source
    }
    fn example(_language: String) -> ExamplePair {
        ExamplePair {
            old: "#!/bin/bash\nNAME=$1\necho \"Hello, $NAME\"\n".to_string(),
            new: "#!/bin/bash\nset -euo pipefail\n\nNAME=${1:-World}\n\ngreet() {\n    local name=$1\n    echo \"Hello, ${name}!\"\n}\n\ngreet \"$NAME\"\n".to_string(),
        }
    }
    fn process(input: String, _language: String, _filename: String) -> String {
        process_impl(&input)
    }
    fn trivia_node_types() -> Vec<String> {
        TRIVIA.iter().map(|s| s.to_string()).collect()
    }
    fn language_ids() -> Vec<String> {
        vec!["bash".to_string()]
    }
    fn language_info() -> Vec<LanguageInfoRecord> {
        language_info_for(Self::language_ids())
    }
    fn priority() -> i32 {
        0
    }
}

export!(BashParser);

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn compliance_process(source: &str) -> String {
        BashParser::process(source.to_string(), "bash".to_string(), String::new())
    }

    fn compliance_detect(filename: &str, content: &str) -> String {
        BashParser::detect_language(filename.to_string(), content.to_string())
    }

    intentumdiff_plugin_sdk::plugin_compliance_tests! {
        process: compliance_process,
        detect_fn: compliance_detect,
        detect_cases: [
            ("code.sh", "", "bash"),
            ("notes.unrecognised-extension", "", ""),
        ],
        grammar_id: "bash",
        language_ids: ["bash"],
        samples: [
            &BashParser::example("bash".to_string()).old,
            &BashParser::example("bash".to_string()).new,
        ],
        exported_grammar_id: BashParser::grammar_id,
        exported_language_ids: BashParser::language_ids,
    }
    use crate::exports::intentdiff::plugin::parser::Guest;
    use intentumdiff_plugin_sdk::testing as t;

    #[test]
    fn grammar_id_nonempty() {
        assert!(!BashParser::grammar_id().is_empty());
    }

    #[test]
    fn language_ids_contain_grammar_id() {
        let gid = BashParser::grammar_id();
        let ids = BashParser::language_ids();
        assert!(
            ids.contains(&gid),
            "language_ids {:?} must contain {:?}",
            ids,
            gid
        );
    }

    #[test]
    fn detect_language_known_ext() {
        let r = BashParser::detect_language("test.sh".to_string(), "".to_string());
        assert_eq!(r.as_str(), "bash");
    }

    #[test]
    fn detect_language_unknown_ext() {
        let r =
            BashParser::detect_language("test.xyz_notareal_ext_9z8y".to_string(), "".to_string());
        assert_eq!(r.as_str(), "");
    }

    #[test]
    fn parser_mode_is_full_parse() {
        assert!(matches!(
            BashParser::get_parser_mode(),
            ParserMode::FullParse
        ));
    }

    #[test]
    fn process_impl_accepts_raw_example_source() {
        let example = BashParser::example(BashParser::grammar_id());
        let out = process_impl(&example.old);
        t::assert_valid_json(&out, "process(raw example)");
        assert!(!out.contains("\"error\""), "{out}");
    }
    #[test]
    fn process_impl_empty_returns_valid_json() {
        let out = process_impl("");
        t::assert_valid_json(&out, "process(empty)");
    }

    #[test]
    fn process_impl_whitespace_returns_valid_json() {
        let out = process_impl("   \n  ");
        t::assert_valid_json(&out, "process(whitespace)");
    }

    // ---- issue #4: test-command comparison / file-test operators -----------------------

    fn collect<'a>(n: &'a serde_json::Value, ty: &str, out: &mut Vec<&'a serde_json::Value>) {
        if n["node_type"] == ty {
            out.push(n);
        }
        if let Some(cs) = n["children"].as_array() {
            for c in cs {
                collect(c, ty, out);
            }
        }
    }

    fn nodes_of(src: &str, ty: &str) -> Vec<serde_json::Value> {
        let out = process_impl(src);
        let v: serde_json::Value = serde_json::from_str(&out).expect("valid json");
        let mut found = Vec::new();
        collect(&v, ty, &mut found);
        found.into_iter().cloned().collect()
    }

    fn test_operator_labels(src: &str) -> Vec<String> {
        nodes_of(src, "test_operator")
            .iter()
            .map(|n| n["label"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn integer_comparison_operator_is_a_source_anchored_leaf() {
        // Exact pair from dynamic/bash/external-derived-edit.
        let old = "status=1\n[ $status -eq 1 ]\n";
        let new = "status=1\n[ $status -ne 1 ]\n";
        for (src, op) in [(old, "-eq"), (new, "-ne")] {
            let ops = nodes_of(src, "test_operator");
            assert_eq!(ops.len(), 1, "{src:?}");
            let n = &ops[0];
            assert_eq!(n["label"], op);
            let p = &n["position"];
            assert_eq!(
                (p["start_line"].as_u64(), p["start_col"].as_u64()),
                (Some(1), Some(10))
            );
            assert_eq!((p["end_line"].as_u64(), p["end_col"].as_u64()), (Some(1), Some(13)));
        }
        let h = |s: &str| nodes_of(s, "binary_expression")[0]["structural_hash"].clone();
        assert_ne!(h(old), h(new));
        let hop = |s: &str| nodes_of(s, "test_operator")[0]["structural_hash"].clone();
        assert_ne!(hop(old), hop(new));
    }

    #[test]
    fn sibling_test_operators_are_retained() {
        for (src, op) in [
            ("[ $a -lt 1 ]\n", "-lt"),
            ("[ $a -gt 1 ]\n", "-gt"),
            ("[ $a -le 1 ]\n", "-le"),
            ("[ $a -ge 1 ]\n", "-ge"),
            ("[[ $a -eq 1 ]]\n", "-eq"),
            ("[ -f x ]\n", "-f"),
            ("[ -d x ]\n", "-d"),
            ("[ -z \"$a\" ]\n", "-z"),
            ("[ -n \"$a\" ]\n", "-n"),
            ("[ $a -nt $b ]\n", "-nt"),
        ] {
            assert_eq!(test_operator_labels(src), vec![op.to_string()], "{src:?}");
        }
    }

    #[test]
    fn test_operator_identity_and_spacing_are_preserved() {
        let base = "status=1\n[ $status -eq 1 ]\n";
        assert_eq!(process_impl(base), process_impl(base), "deterministic");
        let spaced = "status=1\n[  $status   -eq  1 ]\n";
        let h = |s: &str| nodes_of(s, "program")[0]["structural_hash"].clone();
        assert_eq!(h(base), h(spaced), "layout must not change hashes");
        assert_eq!(test_operator_labels(spaced), vec!["-eq".to_string()]);
    }

    #[test]
    fn plain_command_arguments_are_not_test_operators() {
        // `test`/`echo` arguments stay words: no operator leaf is invented for them.
        assert!(test_operator_labels("test $a -eq 1\n").is_empty());
        assert!(test_operator_labels("echo -n hi\n").is_empty());
    }
}


#[cfg(test)]
mod depth_limit_tests {
    use super::*;

    fn error_of(out: &str) -> Option<String> {
        let v: serde_json::Value = serde_json::from_str(out).expect("valid JSON");
        v.get("error").and_then(|e| e.as_str()).map(str::to_string)
    }

    #[test]
    fn deeply_nested_input_is_an_error_not_a_stack_overflow() {
        for input in ["[".repeat(5_000), "(".repeat(5_000), "{".repeat(5_000), "- ".repeat(5_000), "x\n".repeat(5_000)] {
            let out = process_impl(&input);
            serde_json::from_str::<serde_json::Value>(&out).expect("valid JSON");
        }
        for (open, close) in [("[", "]"), ("(", ")"), ("{", "}")] {
            let balanced = format!("{}{}", open.repeat(5_000), close.repeat(5_000));
            let out = process_impl(&balanced);
            assert!(json_depth(&out) <= MAX_OUTPUT_JSON_DEPTH, "{open}: depth {}", json_depth(&out));
            if let Some(message) = error_of(&out) {
                assert!(!message.is_empty());
            }
        }
    }

    #[test]
    fn output_the_host_cannot_read_is_an_error_envelope() {
        let input = format!("{}{}", "[{".repeat(128), "}]".repeat(128));
        let out = process_impl(&input);
        assert!(json_depth(&out) <= MAX_OUTPUT_JSON_DEPTH, "depth {}", json_depth(&out));
    }

    #[test]
    fn json_depth_skips_strings() {
        assert_eq!(json_depth(r#"{"a":["[[[{"]}"#), 2);
        assert_eq!(json_depth(r#"{"a":"\"[["}"#), 1);
    }
}
