use serde_json::{Value, json};
use std::collections::{BTreeSet, HashSet};
use tree_sitter::{Language, Node, Parser};

pub fn slice(path: &str, source: &str, line: usize, direction: &str) -> anyhow::Result<Value> {
    let language = language_for(path)?;
    let mut parser = Parser::new();
    parser.set_language(&language)?;
    let tree = parser
        .parse(source, None)
        .ok_or_else(|| anyhow::anyhow!("parse failed for {path}"))?;
    let root = tree.root_node();
    let Some(function) = find_function(root, line) else {
        anyhow::bail!("no enclosing function at line {line}");
    };
    let mut stmts = Vec::new();
    for child in function.named_children(&mut function.walk()) {
        collect_statements(child, source, &mut Vec::new(), &mut stmts);
    }
    if stmts.is_empty() {
        anyhow::bail!("no sliceable statements at line {line}");
    }
    let seed = stmts
        .iter()
        .enumerate()
        .filter(|(_, s)| s.start_line <= line && line <= s.end_line)
        .min_by_key(|(_, s)| s.end - s.start)
        .map(|(i, _)| i)
        .ok_or_else(|| anyhow::anyhow!("line {line} is not inside a statement"))?;
    let backward =
        direction.eq_ignore_ascii_case("backward") || direction.eq_ignore_ascii_case("back");
    let forward =
        direction.eq_ignore_ascii_case("forward") || direction.eq_ignore_ascii_case("forwards");
    if !backward && !forward {
        anyhow::bail!("direction must be 'forward' or 'backward'");
    }
    let mut selected = BTreeSet::from([seed]);
    let mut frontier = vec![seed];
    while let Some(idx) = frontier.pop() {
        if selected.len() >= 80 {
            break;
        }
        let s = &stmts[idx];
        for (j, candidate) in stmts.iter().enumerate() {
            if selected.contains(&j) {
                continue;
            }
            let data = if backward {
                j < idx && !s.uses.is_disjoint(&candidate.defs)
            } else {
                j > idx && !s.defs.is_disjoint(&candidate.uses)
            };
            let control = if backward {
                j < idx && !s.controls.is_disjoint(&candidate.defs)
            } else {
                j > idx && !s.defs.is_disjoint(&candidate.controls)
            };
            if data || control {
                selected.insert(j);
                frontier.push(j);
                if selected.len() >= 80 {
                    break;
                }
            }
        }
    }
    let rows: Vec<Value> = selected.iter().map(|i| {
        let s = &stmts[*i];
        json!({"line":s.start_line,"end_line":s.end_line,"text":source[s.start..s.end].trim(),"role":if *i==seed{"target"}else{"dependency"}})
    }).collect();
    Ok(
        json!({"path":path,"line":line,"direction":if backward{"backward"}else{"forward"},"function":function_name(function,source),"statements":rows,"truncated":selected.len()>=80,"errors":tree.root_node().has_error()}),
    )
}

pub(crate) fn language_for(path: &str) -> anyhow::Result<Language> {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    let lang = match ext.as_str() {
        "ts" | "mts" | "cts" => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
        "tsx" => tree_sitter_typescript::LANGUAGE_TSX.into(),
        "js" | "jsx" | "mjs" | "cjs" => tree_sitter_javascript::LANGUAGE.into(),
        "rs" => tree_sitter_rust::LANGUAGE.into(),
        "py" | "pyi" => tree_sitter_python::LANGUAGE.into(),
        "java" => tree_sitter_java::LANGUAGE.into(),
        "cs" | "csx" => tree_sitter_c_sharp::LANGUAGE.into(),
        _ => anyhow::bail!("unsupported source language for {path}"),
    };
    Ok(lang)
}

#[derive(Default)]
struct Stmt {
    start: usize,
    end: usize,
    start_line: usize,
    end_line: usize,
    defs: HashSet<String>,
    uses: HashSet<String>,
    controls: HashSet<String>,
}

fn find_function(n: Node<'_>, line: usize) -> Option<Node<'_>> {
    let start = n.start_position().row + 1;
    let end = n.end_position().row + 1;
    if line < start || line > end {
        return None;
    }
    let mut best = None;
    let mut cursor = n.walk();
    for c in n.named_children(&mut cursor) {
        if let Some(found) = find_function(c, line) {
            best = Some(found);
        }
    }
    if best.is_some() {
        return best;
    }
    if is_function(n.kind()) { Some(n) } else { None }
}
fn is_function(k: &str) -> bool {
    matches!(
        k,
        "function_declaration"
            | "function_expression"
            | "arrow_function"
            | "method_definition"
            | "function_item"
            | "function_definition"
            | "lambda"
            | "function_signature_item"
            | "closure_expression"
            | "method_declaration"
            | "constructor_declaration"
            | "local_function_statement"
            | "lambda_expression"
    )
}
fn function_name(n: Node<'_>, s: &str) -> String {
    n.child_by_field_name("name")
        .map(|x| s[x.start_byte()..x.end_byte()].into())
        .unwrap_or_else(|| "anonymous".into())
}

fn collect_statements(
    n: Node<'_>,
    source: &str,
    controls: &mut Vec<HashSet<String>>,
    out: &mut Vec<Stmt>,
) {
    if is_function(n.kind()) {
        return;
    }
    // C# wraps a variable_declaration in a local_declaration_statement.
    // The wrapper has already collected the declared names.
    if n.kind() == "variable_declaration"
        && n.parent()
            .is_some_and(|p| p.kind() == "local_declaration_statement")
    {
        return;
    }
    let condition = if is_control_node(n.kind()) {
        n.child_by_field_name("condition")
            .or_else(|| n.child_by_field_name("value"))
            .or_else(|| n.child_by_field_name("right"))
    } else {
        None
    };
    if let Some(cond) = condition {
        controls.push(identifiers(cond, source));
    } else if is_statement(n.kind())
        || n.parent().is_some_and(|p| {
            p.kind() == "block" && p.named_child(p.named_child_count().saturating_sub(1)) == Some(n)
        })
    {
        let mut st = Stmt {
            start: n.start_byte(),
            end: n.end_byte(),
            start_line: n.start_position().row + 1,
            end_line: n.end_position().row + 1,
            controls: controls.iter().flatten().cloned().collect(),
            ..Stmt::default()
        };
        st.defs = definitions(n, source);
        st.uses = identifiers(n, source);
        if let Some(expr) = python_assignment(n) {
            if expr.kind() == "assignment" {
                st.uses = expr
                    .child_by_field_name("right")
                    .map(|rhs| identifiers(rhs, source))
                    .unwrap_or_default();
            }
        } else {
            for d in &st.defs {
                st.uses.remove(d);
            }
        }
        out.push(st);
    }
    let mut c = n.walk();
    for ch in n.named_children(&mut c) {
        collect_statements(ch, source, controls, out);
    }
    if condition.is_some() {
        controls.pop();
    }
}
fn is_control_node(kind: &str) -> bool {
    matches!(
        kind,
        "if_statement"
            | "elif_clause"
            | "if_expression"
            | "while_statement"
            | "for_statement"
            | "for_expression"
            | "match_expression"
            | "switch_statement"
    )
}
fn is_statement(k: &str) -> bool {
    k.ends_with("_statement")
        || matches!(
            k,
            "lexical_declaration"
                | "variable_declaration"
                | "expression_statement"
                | "return_expression"
                | "let_declaration"
                | "assignment_expression"
                | "short_var_declaration"
                | "local_declaration_statement"
                | "local_variable_declaration"
                | "arrow_expression_clause"
        )
}
fn identifiers(n: Node<'_>, s: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    fn visit(n: Node<'_>, s: &str, o: &mut HashSet<String>) {
        if matches!(
            n.kind(),
            "identifier" | "property_identifier" | "field_identifier"
        ) {
            let x = &s[n.start_byte()..n.end_byte()];
            if !x.is_empty() {
                o.insert(x.into());
            }
        }
        let mut c = n.walk();
        for ch in n.named_children(&mut c) {
            visit(ch, s, o);
        }
    }
    visit(n, s, &mut out);
    out
}
fn python_assignment(n: Node<'_>) -> Option<Node<'_>> {
    if n.kind() != "expression_statement" {
        return None;
    }
    n.named_child(0)
        .filter(|a| matches!(a.kind(), "assignment" | "augmented_assignment"))
}
fn definitions(n: Node<'_>, s: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    match n.kind() {
        "expression_statement" => {
            if let Some(lhs) = python_assignment(n).and_then(|a| a.child_by_field_name("left"))
                && matches!(
                    lhs.kind(),
                    "identifier" | "tuple_pattern" | "list_pattern" | "pattern_list"
                )
            {
                out.extend(identifiers(lhs, s));
            }
        }
        "let_declaration" => {
            if let Some(pattern) = n.child_by_field_name("pattern") {
                out.extend(identifiers(pattern, s))
            }
        }
        "lexical_declaration"
        | "variable_declaration"
        | "local_declaration_statement"
        | "local_variable_declaration" => {
            let mut c = n.walk();
            for ch in n.named_children(&mut c) {
                if ch.kind() == "variable_declaration" {
                    out.extend(definitions(ch, s));
                }
                if matches!(ch.kind(), "variable_declarator" | "let_declaration")
                    && let Some(p) = ch
                        .child_by_field_name("name")
                        .or_else(|| ch.child_by_field_name("pattern"))
                {
                    out.extend(identifiers(p, s));
                }
            }
        }
        "assignment_expression" | "augmented_assignment_expression" | "short_var_declaration" => {
            if let Some(lhs) = n
                .child_by_field_name("left")
                .or_else(|| n.child_by_field_name("lhs"))
            {
                out.extend(identifiers(lhs, s));
            }
        }
        _ => {}
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn backward_slice_keeps_computation_and_drops_logging() {
        let src = "function total(items, user, address) {\n const subtotal = calculateSubtotal(items);\n const discount = calculateDiscount(user, subtotal);\n const shipping = calculateShipping(address);\n logAnalytics(user);\n const total = subtotal - discount + shipping;\n return total;\n}";
        let value = slice("cart.ts", src, 6, "backward").unwrap();
        let rows = value["statements"].as_array().unwrap();
        let texts = rows
            .iter()
            .filter_map(|r| r["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(texts.contains("subtotal"));
        assert!(texts.contains("discount"));
        assert!(texts.contains("shipping"));
        assert!(!texts.contains("logAnalytics"));
    }
}
