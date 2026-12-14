use codebase_graph::{Reader, Workspace};
use serde_json::{Value, json};
use std::fs;
use tempfile::tempdir;

fn query(r: &mut Reader, v: Value) -> Value {
    r.query(&serde_json::from_value(v).unwrap(), None).unwrap()
}

#[test]
fn python_packages_scopes_and_incremental_rebinding() {
    let dir = tempdir().unwrap();
    let write = |path: &str, source: &str| {
        let path = dir.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, source).unwrap();
    };
    write(
        "src/shop/__init__.py",
        "from .service import checkout as purchase\n",
    );
    write(
        "src/shop/prices.py",
        "def net():\n    \"\"\"Calculate final invoice amount.\"\"\"\n    return 10\n",
    );
    write("src/shop/prices.pyi", "def net() -> int: ...\n");
    write(
        "src/shop/service.py",
        r#"from . import prices as p
from .types import Order

def receipt(): return 0
class Cart(Order):
    def receipt(self): return 1
    def run(self): return self.receipt() + receipt()
async def checkout():
    def subtotal():
        return p.net()
    return subtotal() + Cart.run(None)
def immediate():
    return Cart().run()
def via_instance():
    cart = Cart()
    return cart.run()
def reassigned():
    cart = Cart()
    cart = unknown()
    return cart.run()
"#,
    );
    write("src/shop/types.pyi", "class Order: ...\n");
    write(
        "src/shop/views/admin.py",
        "from ..prices import net as total\ndef summary(): return total()\n",
    );
    write(
        "tests/test_shop.py",
        r#"import shop.service
from shop import purchase
from shop.prices import net as calculate
def test_purchase(): purchase()
def test_direct(): shop.service.checkout()
def test_shadow(calculate): calculate()
def test_local():
    from shop import purchase as lazy
    lazy()
def test_unimported(): lazy()
"#,
    );
    for path in [
        "myenv/pyvenv.cfg",
        "myenv/hidden.py",
        "venv/x.py",
        "site-packages/x.py",
        "__pycache__/x.py",
        ".venv/x.py",
    ] {
        write(path, "");
    }
    let ws = Workspace::open(dir.path()).unwrap();
    let rev = ws.build().unwrap().revision;
    assert_eq!(rev.files, 7);
    assert!(rev.pending.is_empty(), "{rev:?}");
    let mut r = ws.reader().unwrap();
    let trace =
        |r: &mut Reader, from: &str, to: &str| query(r, json!({"op":"trace","from":from,"to":to}));
    let net = "src/shop/prices.py#net";
    for (origin, goal, hops) in [
        ("test_purchase", net, 3),
        ("test_direct", net, 3),
        ("summary", net, 1),
        ("Cart.run", "Cart.receipt", 1),
        ("Cart.run", "src/shop/service.py#receipt", 1),
        ("via_instance", "Cart.run", 1),
        ("immediate", "Cart.run", 1),
        ("test_local", net, 3),
    ] {
        let got = trace(&mut r, origin, goal);
        assert_eq!(got["hops"], hops, "{origin}->{goal} {got}");
    }
    assert_eq!(trace(&mut r, "test_shadow", net)["status"], "no_match");
    assert_eq!(trace(&mut r, "test_unimported", net)["status"], "no_match");
    assert_eq!(
        trace(&mut r, "reassigned", "Cart.run")["status"],
        "no_match"
    );
    assert_eq!(
        trace(&mut r, "test_direct", "src/shop/prices.pyi#net")["status"],
        "no_match"
    );
    let inherited = query(
        &mut r,
        json!({"op":"trace","from":"Cart","to":"Order","relations":"IMPLEMENTS"}),
    );
    assert_eq!(inherited["hops"], 1, "{inherited}");
    let impact = query(&mut r, json!({"op":"impact","symbol":net,"depth":4}));
    assert_eq!(
        impact["candidate_tests"].as_array().unwrap().len(),
        3,
        "{impact}"
    );
    let search = query(&mut r, json!({"op":"search","query":"invoice"}));
    assert!(search.to_string().contains(net), "{search}");
    write("src/shop/prices.py", "def gross(): return 15\n");
    ws.build().unwrap();
    assert_eq!(
        trace(&mut r, "test_purchase", "gross")["status"],
        "no_match"
    );
    let gaps = query(
        &mut r,
        json!({"op":"analyze","method":"gaps","symbol":"checkout.subtotal"}),
    );
    assert!(gaps.to_string().contains("p.net"), "{gaps}");
    write("src/shop/prices.py", "def net(:\n");
    assert_eq!(ws.build().unwrap().revision.pending, ["src/shop/prices.py"]);
    write("src/shop/prices.py", "def net(): return 15\n");
    ws.build().unwrap();
    assert_eq!(trace(&mut r, "test_purchase", net)["hops"], 3);
}

#[test]
fn python_slices_follow_assignments_and_conditions() {
    let src = "def main(item):\n    amount = price(item)\n    amount += fee()\n    active = enabled()\n    unrelated = audit()\n    if active:\n        return amount\n";
    for (direction, line, lines) in [
        ("backward", 7, vec![2, 3, 4, 7]),
        ("forward", 2, vec![2, 3, 7]),
    ] {
        let result = codebase_graph::slice::slice("shop.py", src, line, direction).unwrap();
        assert_eq!(
            result["statements"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s["line"].as_u64().unwrap())
                .collect::<Vec<_>>(),
            lines,
            "{result}"
        );
    }
}

#[test]
fn python_imports_do_not_guess_between_source_roots_or_star_exports() {
    let dir = tempdir().unwrap();
    fs::create_dir(dir.path().join("src")).unwrap();
    for path in ["mod_a.py", "src/mod_a.py", "mod_b.py"] {
        fs::write(dir.path().join(path), "def helper(): pass\n").unwrap();
    }
    fs::write(
        dir.path().join("app.py"),
        "import mod_a\nfrom mod_b import *\ndef go(): mod_a.helper(); helper()\n",
    )
    .unwrap();
    let ws = Workspace::open(dir.path()).unwrap();
    ws.build().unwrap();
    let mut r = ws.reader().unwrap();
    for key in ["mod_a.py#helper", "src/mod_a.py#helper", "mod_b.py#helper"] {
        assert_eq!(
            query(&mut r, json!({"op":"trace","from":"go","to":key}))["status"],
            "no_match"
        );
    }
}
