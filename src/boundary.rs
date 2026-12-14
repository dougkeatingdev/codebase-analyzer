use crate::syntax::{Boundary, Def};
use std::collections::HashSet;
use tree_sitter::Node;

fn text<'a>(node: Node<'_>, source: &'a str) -> &'a str {
    &source[node.start_byte()..node.end_byte()]
}

fn child<'a>(node: Node<'a>, field: &str) -> Option<Node<'a>> {
    node.child_by_field_name(field)
}

fn named(node: Node<'_>) -> Vec<Node<'_>> {
    (0..node.named_child_count())
        .filter_map(|i| node.named_child(i))
        .collect()
}

fn literal(node: Node<'_>, source: &str) -> Option<String> {
    match node.kind() {
        "string" => {
            let raw = text(node, source);
            Some(raw.get(1..raw.len().saturating_sub(1))?.to_string())
        }
        "template_string" if !contains_substitution(node) => {
            let raw = text(node, source);
            Some(raw.get(1..raw.len().saturating_sub(1))?.to_string())
        }
        _ => None,
    }
}

fn contains_substitution(node: Node<'_>) -> bool {
    if node.kind() == "template_substitution" {
        return true;
    }
    (0..node.named_child_count())
        .filter_map(|i| node.named_child(i))
        .any(contains_substitution)
}

fn args(call: Node<'_>) -> Vec<Node<'_>> {
    child(call, "arguments").map(named).unwrap_or_default()
}

fn enclosing_owner(node: Node<'_>, defs: &[Def]) -> String {
    defs.iter()
        .filter(|d| d.span.start <= node.start_byte() && d.span.end >= node.end_byte())
        .min_by_key(|d| d.span.end - d.span.start)
        .map(|d| d.name.clone())
        .unwrap_or_default()
}

fn member_method<'s>(function: Node<'_>, source: &'s str) -> Option<&'s str> {
    if !matches!(
        function.kind(),
        "member_expression" | "optional_member_expression"
    ) {
        return None;
    }
    child(function, "property").map(|p| text(p, source))
}

fn named_handler(node: Node<'_>, source: &str) -> Option<String> {
    if matches!(
        node.kind(),
        "identifier" | "member_expression" | "optional_member_expression"
    ) {
        Some(text(node, source).to_string())
    } else {
        None
    }
}

fn route_boundary(call: Node<'_>, source: &str) -> Option<Boundary> {
    let function = child(call, "function")?;
    let method = member_method(function, source)?;
    let receiver = child(function, "object").map(|n| text(n, source))?;
    if !(matches!(receiver, "app" | "router" | "this.app" | "this.router")
        || receiver.ends_with(".app")
        || receiver.ends_with(".router"))
    {
        return None;
    }
    let verb = match method {
        "get" => "GET",
        "post" => "POST",
        "put" => "PUT",
        "delete" => "DELETE",
        "patch" => "PATCH",
        _ => return None,
    };
    let args = args(call);
    let contract_node = *args.first()?;
    let path = literal(contract_node, source)?;
    if !path.starts_with('/') {
        return None;
    }
    let handler = named_handler(*args.last()?, source)?;
    Some(Boundary {
        owner: handler,
        kind: "HANDLES".into(),
        contract: format!("{verb} {path}"),
        span: contract_node.into(),
        outbound: None,
    })
}

fn event_boundary(call: Node<'_>, source: &str, defs: &[Def]) -> Option<Boundary> {
    let function = child(call, "function")?;
    let method = member_method(function, source)?;
    let kind = match method {
        "publish" | "emit" => "PUBLISHES",
        "subscribe" | "on" => "SUBSCRIBES_TO",
        _ => return None,
    };
    let args = args(call);
    let contract_node = *args.first()?;
    let event = literal(contract_node, source)?;
    let owner = if kind == "SUBSCRIBES_TO" {
        args.iter()
            .skip(1)
            .find_map(|arg| named_handler(*arg, source))
            .unwrap_or_else(|| enclosing_owner(call, defs))
    } else {
        enclosing_owner(call, defs)
    };
    Some(Boundary {
        owner,
        kind: kind.into(),
        contract: format!("event {event}"),
        span: contract_node.into(),
        outbound: None,
    })
}

fn walk(
    node: Node<'_>,
    source: &str,
    defs: &[Def],
    service_sites: &HashSet<(usize, usize)>,
    out: &mut Vec<Boundary>,
) {
    // A proven broker call such as channel.publish(exchange, key, body)
    // does not also represent a generic event named after the exchange.
    if node.kind() == "call_expression"
        && !service_sites.contains(&(node.start_byte(), node.end_byte()))
    {
        let boundary = route_boundary(node, source).or_else(|| event_boundary(node, source, defs));
        if let Some(boundary) = boundary {
            out.push(boundary);
        }
    }
    for child in named(node) {
        walk(child, source, defs, service_sites, out);
    }
}

/// Extract literal HTTP and event contracts from an already-parsed JS/TS tree.
pub fn extract(root: Node<'_>, source: &str, defs: &[Def]) -> Vec<Boundary> {
    let mut out = Vec::new();
    let (http, services) = crate::js_http::extract(root, source);
    let service_sites = services
        .iter()
        .map(|s| (s.site.start, s.site.end))
        .collect();
    walk(root, source, defs, &service_sites, &mut out);
    out.extend(crate::external::boundaries(http, defs));
    out.extend(crate::external::services(services, defs));
    out.sort_by_key(|item| item.span.start);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tree_sitter::{Language, Parser};

    fn parse(source: &str) -> (tree_sitter::Tree, Vec<Def>) {
        let language: Language = tree_sitter_javascript::LANGUAGE.into();
        let mut parser = Parser::new();
        parser.set_language(&language).unwrap();
        (parser.parse(source, None).unwrap(), Vec::new())
    }

    #[test]
    fn extracts_literal_routes_requests_and_events() {
        let source = "function load(){ fetch('/v1/orders', {method: 'post'}); bus.publish('orders.v1', value); } app.get('/v1/orders', load); bus.on('orders.v1', handleOrders);";
        let (tree, defs) = parse(source);
        let found = extract(tree.root_node(), source, &defs);
        assert!(
            found.iter().any(|b| b.kind == "HANDLES"
                && b.owner == "load"
                && b.contract == "GET /v1/orders")
        );
        assert!(
            found
                .iter()
                .any(|b| b.kind == "REQUESTS" && b.contract == "POST /v1/orders")
        );
        assert!(
            found
                .iter()
                .any(|b| b.kind == "PUBLISHES" && b.contract == "event orders.v1")
        );
        assert!(
            found
                .iter()
                .any(|b| b.kind == "SUBSCRIBES_TO" && b.owner == "handleOrders")
        );
    }

    #[test]
    fn ignores_dynamic_contracts_unknown_methods_and_anonymous_routes() {
        let source = "app.get(`/v1/${id}`, handler); app.trace('/v1/a', handler); app.post('/v1/a', (req) => {}); other.get('/v1/a', handler); app.get('v1/a', handler); fetch(path); fetch('/v1/a', options); fetch('/v1/a', {...options}); bus.emit(prefix + '.v1', x);";
        let (tree, defs) = parse(source);
        let found = extract(tree.root_node(), source, &defs);
        assert_eq!(found.len(), 3);
        assert!(
            found
                .iter()
                .all(|b| b.contract.is_empty() && b.outbound.is_some())
        );
    }
}
