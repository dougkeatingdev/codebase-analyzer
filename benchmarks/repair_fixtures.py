"""Offline matched repair fixtures. Run selftest before collecting a suite."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
BASE = ROOT / "tmp/repairs"
MODES = ("plain", "optional", "first")
CRATES = {"distance": ("strsim", "0.11.1"), "ignore": ("ignore", "0.4.35")}
ISSUES = {
    "distance": "Normalized Levenshtein similarity overestimates matches with Unicode text. "
                "For example, 'café' and 'cafe' should score 0.75, and '猫' and '犬' should score 0.",
    "ignore": r"Gitignore rules for filenames ending in a literal space stopped working. "
              r"For example, the rule 'report\ ' should match 'report ' but not 'report'.",
    "orders": "Checkout and quotes sometimes undercharge by one cent. For example, a price "
              "of 101 cents should cost 86 at checkout and 91 in a quote.",
}
# The first file is the only one modified during preparation.
FILES = {
    "distance": ["src/lib.rs"],
    "ignore": ["src/gitignore.rs"],
    "orders": ["discount.ts", "index.ts", "orders.ts", "orders.test.ts"],
}
MUTATIONS = {
    "distance": ("levenshtein(a, b) as f64) / (a.chars().count().max(b.chars().count())",
                 "levenshtein(a, b) as f64) / (a.len().max(b.len())"),
    "ignore": ("line = trim_trailing_unescaped_spaces(line);", "line = line.trim_end();"),
    "orders": ("Math.round(", "Math.floor("),
}

# Each probe returns three reproductions followed by five unaffected controls.
PROBES = {
    "distance": r"""
use strsim::normalized_levenshtein as score;
fn main() {
    let cases = [
        ("é", "", 0.0), ("a🐈", "ab", 0.5), ("東西南", "東南", 2.0/3.0),
        ("", "", 1.0), ("xyz", "", 0.0), ("猫", "猫", 1.0),
        ("kitten", "sitting", 4.0/7.0), ("ab", "ba", 0.0),
    ];
    println!("{:?}", cases.map(|(a,b,want)|
        std::panic::catch_unwind(|| (score(a,b)-want).abs() < 1e-10).unwrap_or(false)));
}
""",
    "ignore": r"""
use ignore::gitignore::GitignoreBuilder;
fn main() {
    let cases = [
        (r"draft\ ", "draft ", true), (r"docs/a\   ", "docs/a ", true),
        (r"x\ \ ", "x  ", true),
        ("log   ", "log", true), ("log   ", "log ", false),
        ("*.rs", "lib.rs", true), ("#comment", "#comment", false),
        ("a b", "a b", true),
    ];
    println!("{:?}", cases.map(|(line,path,want)| std::panic::catch_unwind(|| {
        let mut b = GitignoreBuilder::new(".");
        b.add_line(None, line).is_ok()
            && b.build().is_ok_and(|g| g.matched(path, false).is_ignore() == want)
    }).unwrap_or(false)));
}
""",
    "orders": """
const {checkout, quote} = require("./orders");
const {applyDiscount} = require("./shipping");
const cases = [
    [checkout, 110, 94], [quote, 213, 192], [checkout, 302, 257],
    [checkout, 0, 0], [quote, 200, 180], [checkout, 104, 88],
    [quote, 109, 98], [applyDiscount, 40, 35],
];
console.log(JSON.stringify(cases.map(([fn, input, want]) => {
    try { return fn(input) === want; } catch { return false; }
})));
""",
}


def sources():
    metadata = subprocess.check_output(
        ["cargo", "metadata", "--offline", "--locked", "--format-version", "1"], cwd=ROOT)
    paths = {(p["name"], p["version"]): Path(p["manifest_path"]).parent
             for p in json.loads(metadata)["packages"]}
    return {**{task: paths[key] for task, key in CRATES.items()}, "orders": ROOT / "examples/orders"}


def fixture(task, source, root, seeded):
    root.mkdir(parents=True)
    if task in CRATES:
        shutil.copyfile(source / "Cargo.toml", root / "Cargo.toml")
        shutil.copytree(source / "src", root / "src", copy_function=shutil.copyfile)
    else:
        for path in source.glob("*.ts"):
            shutil.copyfile(path, root / path.name)
    if seeded:
        path = root / FILES[task][0]
        old, new = (s.encode() for s in MUTATIONS[task])
        content = path.read_bytes()
        if content.count(old) != 1:
            raise ValueError(f"Unexpected original source in {path}")
        path.write_bytes(content.replace(old, new))


def prepare(suite):
    paths = sources()
    suite.mkdir(parents=True)
    tasks = []
    for task, issue in ISSUES.items():
        for mode in MODES:
            fixture(task, paths[task], suite / f"{task}-{mode}/srcroot", True)
        tasks.append(dict(task=task, issue=issue, expected_files=FILES[task]))
    (suite / "tasks.json").write_text(json.dumps(tasks, indent=2) + "\n", encoding="utf8")


def prompts(suite, runner):
    """Prepare snapshots centrally and print one independent assignment per trial."""
    briefs = {}
    for task in json.loads((suite / "tasks.json").read_text(encoding="utf8")):
        for mode in MODES:
            case = f"{task['task']}-{mode}"
            if (suite / case / "events.jsonl").exists():
                raise ValueError(f"{case} already started")
            if mode != "plain":
                subprocess.run([runner, suite.name, case, "index"], cwd=ROOT, check=True)
            policy = {
                "plain": "No graph tools in this condition.",
                "optional": "Graph MCP is optional. You can also run",
                "first": "Use graph MCP first as your primary navigation tool, then file actions as needed. You can run",
            }[mode]
            if mode != "plain":
                policy += (" `mcp context 'query=issue or symbol' task=bug tokens=600`, "
                           "`mcp search 'query=words' limit=3`, `mcp impact 'symbol=key'` "
                           "or `mcp trace from=key to=key`.")
            path = str(runner).replace("'", "''")
            briefs[case] = (
                f"Blind repair trial. Solve only this issue in an isolated package. {task['issue']} "
                "Use only the instrumented workbench through PowerShell (functions.exec tools.exec_command). "
                f"Prefix EVERY command with `& '{path}' {suite.name} {case} ` and append one action. "
                "Available actions: list | find 'case-insensitive literal' [path-substring] | "
                "read path firstLine lastLine (1-based max 100) | edit path 'unique exact old substring' "
                f"'replacement' | finish. {policy} No other filesystem or project memory access, tests, "
                "helpers or agents. Solve the underlying cause with minimal production changes. "
                "Source read and patch through this workbench only. Hidden tests run centrally after you finish. "
                "At most 12 actions, then always invoke finish. Return one-sentence summary.")
    print(json.dumps(briefs, indent=2))


def build(task, root, work, probe=None):
    if task == "orders":
        tsc = ROOT / "node_modules/typescript/bin/tsc"
        if not tsc.is_file():
            raise FileNotFoundError(tsc)
        (work / "probe.js").write_text(PROBES[task], encoding="utf8")
        command = ["node", tsc, "--outDir", work, "--target", "es2020", "--module", "commonjs",
                   root / "orders.ts", root / "shipping.ts"]
        run = ["node", "probe.js"]
    else:
        name = CRATES[task][0]
        (work / "src").mkdir()
        (work / "src/main.rs").write_text(probe or PROBES[task], encoding="utf8")
        (work / "Cargo.toml").write_text(
            '[workspace]\n[package]\nname="probe"\nversion="0.1.0"\nedition="2021"\n'
            f'[dependencies]\n{name} = {{ path = {json.dumps(root.as_posix())} }}\n',
            encoding="utf8")
        shutil.copyfile(ROOT / "Cargo.lock", work / "Cargo.lock")
        command = ["cargo", "build", "--offline", "--quiet", "--message-format=json",
                   "--target-dir", work / "target"]
        run = [work / "target/debug" / ("probe.exe" if os.name == "nt" else "probe")]
    result = subprocess.run(command, cwd=work, capture_output=True, timeout=180)
    if result.returncode:
        # Only attribute source diagnostics to an attempted repair. Missing tools,
        # uncached dependencies and linker failures must stop the benchmark.
        if task == "orders":
            if re.search(rb"\.ts\(\d+,\d+\): error TS", result.stdout):
                return None
        else:
            for line in result.stdout.splitlines():
                event = json.loads(line)
                if (event.get("reason") == "compiler-message"
                        and event["message"]["level"] == "error"
                        and event["message"]["spans"]
                        and event["target"]["name"] in (name, "probe")):
                    return None
        raise RuntimeError((result.stderr or result.stdout).decode(errors="replace"))
    return run


def check(task, root, probe=None, count=8):
    if not root.is_dir():
        raise FileNotFoundError(root)
    with tempfile.TemporaryDirectory(dir=root.parent.parent) as directory:
        work = Path(directory)
        run = build(task, root, work, probe)
        if run is None:
            return None
        output = subprocess.check_output(run, cwd=work, timeout=30)
        results = json.loads(output.splitlines()[-1])
        if len(results) != count or any(type(v) is not bool for v in results):
            raise ValueError("Invalid probe results")
        return results


def grade(task, root):
    results = check(task, root)
    if results is None:
        return dict(compiled=False, fixed=False, regressions=0, checks=0)
    return dict(compiled=True, fixed=all(results[:3]),
                regressions=results[3:].count(False), checks=len(results))


def audit(suites):
    """Post-trial checks. Keep these separate from the original eight per repair."""
    probe = r"""
use ignore::gitignore::GitignoreBuilder;
fn main() {
    let cases = [
        ("log\t", "log\t", true), ("log\t", "log", false),
        ("x\u{a0}", "x\u{a0}", true), ("x\u{a0}", "x", false),
    ];
    println!("{:?}", cases.map(|(rule,path,want)| {
        let mut b = GitignoreBuilder::new(".");
        b.add_line(None, rule).is_ok()
            && b.build().is_ok_and(|g| g.matched(path, false).is_ignore() == want)
    }));
}
"""
    cache, results = {}, {}
    with tempfile.TemporaryDirectory(dir=BASE) as tmp:
        roots = {}
        source = sources()["ignore"]
        for label in ("pristine", "seeded"):
            root = Path(tmp) / label / "srcroot"
            fixture("ignore", source, root, label == "seeded")
            roots[label] = root
        for suite in suites:
            for mode in MODES:
                roots[f"{suite}/{mode}"] = BASE / suite / f"ignore-{mode}/srcroot"
        for label, root in roots.items():
            # Group identical repairs, excluding generated index files.
            files = [root / "Cargo.toml", *sorted((root / "src").rglob("*.rs"))]
            key = tuple((p.relative_to(root), hashlib.sha256(p.read_bytes()).digest())
                        for p in files)
            if key not in cache:
                cache[key] = check("ignore", root, probe, 4)
            results[label] = cache[key]
    print(json.dumps(results, indent=2))


def selftest():
    paths = sources()
    BASE.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=BASE) as directory:
        for task, source in paths.items():
            for seeded in (False, True):
                root = Path(directory) / f"{task}-{seeded}/srcroot"
                fixture(task, source, root, seeded)
                results = check(task, root)
                if results != [not seeded] * 3 + [True] * 5:
                    raise RuntimeError(f"{task} seeded={seeded} gave {results}")
            print(f"{task} passed")


def report(suite, runner):
    """Run only after reviewing the edits. The probes execute the candidate code."""
    runner = runner.resolve()
    cg = "codegraph.exe" if os.name == "nt" else "codegraph"
    binary = runner.with_name(cg)
    if not binary.exists():
        binary = runner.parent.parent / cg
    rows = []
    for task in ISSUES:
        for mode in MODES:
            case = f"{task}-{mode}"
            metrics = json.loads(subprocess.check_output(
                [runner, suite.name, case, "report"], cwd=ROOT))
            result = grade(task, suite / case / "srcroot")
            rows.append(dict(task=task, mode=mode, **metrics, **result))
    totals = {}
    for mode in MODES:
        group = [row for row in rows if row["mode"] == mode]
        totals[mode] = {k: sum(r[k] for r in group) for k in
                        ("actions", "elapsed_ms", "tool_tokens", "off_target_source_reads",
                         "checks", "regressions", "errors")}
        totals[mode]["successful_repairs"] = sum(
            r["compiled"] and r["fixed"] and not r["regressions"] for r in group)
        totals[mode]["mcp_calls"] = sum(r["operations"].get("mcp", 0) for r in group)
    print(json.dumps(dict(suite=suite.name,
                          binary_sha256=hashlib.sha256(binary.read_bytes()).hexdigest(),
                          totals=totals, trials=rows), indent=2))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("selftest")
    commands.add_parser("audit").add_argument("suites", nargs="+")
    commands.add_parser("prepare").add_argument("suite")
    for command in ("prompts", "report"):
        aggregate = commands.add_parser(command)
        aggregate.add_argument("suite")
        aggregate.add_argument("runner", type=Path)
    grader = commands.add_parser("grade")
    grader.add_argument("suite")
    grader.add_argument("case", choices=[f"{t}-{m}" for t in ISSUES for m in MODES])
    args = parser.parse_args()
    if args.command == "selftest":
        return selftest()
    if args.command == "audit":
        if not all(re.fullmatch("[a-zA-Z0-9]+", s) for s in args.suites):
            parser.error("suite names must be alphanumeric")
        return audit(args.suites)
    if not re.fullmatch("[a-zA-Z0-9]+", args.suite):
        parser.error("suite must be alphanumeric")
    suite = BASE / args.suite
    if args.command == "prepare":
        prepare(suite)
    elif args.command == "prompts":
        prompts(suite, args.runner.resolve())
    elif args.command == "report":
        report(suite, args.runner)
    else:
        print(json.dumps(grade(args.case.split("-")[0], suite / args.case / "srcroot")))


if __name__ == "__main__":
    main()
