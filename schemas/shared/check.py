"""Checks that a repository keeps to the boundaries between the four products.

    python3 schemas/shared/check.py .                    this repository
    python3 schemas/shared/check.py ../A ../B ../C ../D  and that they agree

This folder is written in PyReverseETL and copied to the others unchanged:
`--copy-to <repository>` copies it, and `--seal` renews SHA256SUMS after an
edit. Needs nothing but Python.
"""

import hashlib
import json
import re
import shutil
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
CODE = {".rs", ".py", ".sql", ".ts", ".tsx", ".js", ".kt", ".swift", ".toml", ".json", ".yml", ".yaml", ".sh", ".md"}
TESTS = re.compile(r"(^|/)(tests?|testing|examples|fixtures|e2e|__tests__)(/|$)|(^|/)CHANGELOG\.md$|\.test\.|_test\.")
TYPES = {"object": dict, "array": list, "string": str, "boolean": bool, "null": type(None), "number": (int, float)}


def load(name):
    return json.loads((HERE / name).read_text())


def errors(schema, value, at="$"):
    """The parts of JSON Schema these contracts use."""
    out = []
    wanted = schema.get("type")
    if wanted:
        wanted = wanted if isinstance(wanted, list) else [wanted]
        if not any(isinstance(value, TYPES[t]) for t in wanted):
            return [f"{at} is not {' or '.join(wanted)}"]
    if "const" in schema and value != schema["const"]:
        out.append(f"{at} is not {schema['const']!r}")
    if "enum" in schema and value not in schema["enum"]:
        out.append(f"{at} is none of {schema['enum']}")
    if isinstance(value, str):
        if len(value) < schema.get("minLength", 0) or len(value) > schema.get("maxLength", len(value)):
            out.append(f"{at} is too short or too long")
        if "pattern" in schema and not re.search(schema["pattern"], value):
            out.append(f"{at} does not match {schema['pattern']}")
    if isinstance(value, dict):
        out += [f"{at}.{k} is missing" for k in schema.get("required", []) if k not in value]
        for key, rule in schema.get("properties", {}).items():
            if key in value:
                out += errors(rule, value[key], f"{at}.{key}")
    if isinstance(value, list) and "items" in schema:
        for i, item in enumerate(value):
            out += errors(schema["items"], item, f"{at}[{i}]")
    return out


def validate(contract, value):
    """Problems of `value` under a contract such as `engagement.event.v1`."""
    out = errors(load(f"{contract}.json"), value)
    if contract.endswith("event.v1") and not out:
        known = load("events.json")["events"].get(value["event_type"])
        if not known:
            out.append(f"{value['event_type']} is not in events.json")
        elif known["producer"] != value["source"]:
            out.append(f"{value['event_type']} is {known['producer']}'s, not {value['source']}'s")
    return out


def sums(folder):
    files = sorted(p for p in folder.rglob("*") if p.is_file() and p.name != "SHA256SUMS" and "__pycache__" not in p.parts)
    return "".join(f"{hashlib.sha256(p.read_bytes()).hexdigest()}  {p.relative_to(folder).as_posix()}\n" for p in files)


def tracked(repo):
    """Files git knows or would add, so nothing built or downloaded."""
    out = subprocess.run(["git", "-C", str(repo), "ls-files", "-co", "--exclude-standard"], capture_output=True, text=True, check=True)
    return [f for f in out.stdout.splitlines() if Path(f).suffix in CODE and not f.startswith("schemas/shared/")]


def product_of(repo, products):
    """By its own package name, whatever the folder is called."""
    names = "\n".join((repo / f).read_text() for f in ("pyproject.toml", "Cargo.toml") if (repo / f).exists()).lower()
    for key, p in products.items():
        if any(re.search(rf'^name\s*=\s*"{re.escape(n)}"', names, re.MULTILINE) for n in p["packages"]):
            return key
    raise SystemExit(f"{repo} is none of the products in ownership.json")


def dependencies(path, text):
    """Lines of a manifest that may name a dependency."""
    if path.name == "Cargo.toml":
        part = None
        for line in text.splitlines():
            if line.startswith("["):
                part = line
            elif part and "dependencies" in part and (m := re.match(r'\s*"?([\w-]+)"?\s*=', line)):
                yield m[1]
    elif path.name == "pyproject.toml":
        for block in re.findall(r"dependencies\s*=\s*\[(.*?)\]", text, re.DOTALL):
            yield from re.findall(r'"([\w-]+)', block)
    elif path.name == "package.json":
        found = json.loads(text)
        for part in ("dependencies", "devDependencies", "peerDependencies"):
            yield from found.get(part, {})


def check(repo):
    ownership, events = load("ownership.json"), load("events.json")["events"]
    products = ownership["products"]
    me = product_of(repo, products)
    others = {k: p for k, p in products.items() if k != me}
    found = []
    shared = repo / "schemas" / "shared"
    if not (shared / "SHA256SUMS").exists():
        found.append("schemas/shared is missing")
    elif (shared / "SHA256SUMS").read_text() != sums(shared):
        found.append("schemas/shared was edited here: change it in PyReverseETL, then copy it")

    foreign = {n: k for k, p in others.items() for n in p["packages"]}
    imports = re.compile(r"^\s*(?:from|import)\s+(" + "|".join(n for n in foreign if "-" not in n) + r")\b", re.MULTILINE)
    tables = re.compile(r"\bCREATE TABLE (?:IF NOT EXISTS )?\"?(" + "|".join(products[me]["forbidden_tables"]) + r")\"?\s*\(", re.IGNORECASE)
    dropped = re.compile(r"\bDROP TABLE (?:IF EXISTS )?([\w, ]+)", re.IGNORECASE)
    theirs = [t for k, names in ownership["private_tables"].items() if k != me for t in names]
    reads = re.compile(r"(?:\b(?:FROM|JOIN|INTO|UPDATE)\s+|create-workflow\s+\S+\s+(?:\"[^\"]*\"|\S+)\s+(?:postgres|mysql)\s+)\"?("
                       + "|".join(map(re.escape, theirs)) + r")\b", re.IGNORECASE) if theirs else None
    literal = re.compile(r"[\"'`](" + "|".join(map(re.escape, events)) + r")[\"'`]")
    made, gone = {}, set()
    for name in tracked(repo):
        path = repo / name
        try:
            text = path.read_text()
        except (UnicodeDecodeError, FileNotFoundError):
            continue
        for dep in dependencies(path, text):
            if dep.lower() in foreign:
                found.append(f"{name}: depends on {dep}, of {foreign[dep.lower()]}")
        if TESTS.search(name):
            continue
        # Shell commands in documents go over several lines.
        joined = text.replace("\\\n", " ")
        if path.suffix == ".py":
            found += [f"{name}: imports {m[1]}, of {foreign[m[1]]}" for m in imports.finditer(text)]
        if reads:
            found += [f"{name}: reads {m[1]} from another product's database" for m in reads.finditer(joined)]
        if path.suffix in (".sql", ".rs") and "/down/" not in name:
            for m in tables.finditer(text):
                made.setdefault(m[1].lower(), name)
            gone |= {t.strip().lower() for m in dropped.finditer(text) for t in m[1].split(",")}
        if path.suffix in (".rs", ".py", ".sql"):
            for m in literal.finditer(text):
                e = events[m[1]]
                if me != e["producer"] and me not in e["consumers"] and me != "pyreverseetl":
                    found.append(f"{name}: uses {m[1]}, which is not for {me}")
    found += [f"{where}: keeps {t}, which {me} must not own" for t, where in made.items() if t not in gone]
    return me, found


def contracts():
    found = []
    ownership, events = load("ownership.json")["products"], load("events.json")["events"]
    for path in sorted((HERE / "examples").glob("*.json")):
        found += [f"examples/{path.name}: {e}" for e in validate(path.stem, json.loads(path.read_text()))]
    for name, e in events.items():
        if not any(name.startswith(p) for p in ownership[e["producer"]]["event_prefix"]):
            found.append(f"{name} does not look like {e['producer']}'s")
    owned = {}
    for key, p in ownership.items():
        for what in p["owns"]:
            if what in owned:
                found.append(f"{what} has two owners: {owned[what]} and {key}")
            owned[what] = key
    return found


def main(args):
    if args == ["--seal"]:
        (HERE / "SHA256SUMS").write_text(sums(HERE))
        return 0
    if args[:1] == ["--copy-to"]:
        for repo in args[1:]:
            to = Path(repo) / "schemas" / "shared"
            if to.exists():
                shutil.rmtree(to)
            shutil.copytree(HERE, to, ignore=shutil.ignore_patterns("__pycache__"))
        return 0
    bad = contracts()
    copies = {}
    for repo in map(Path, args or ["."]):
        me, found = check(repo.resolve())
        bad += [f"{me}: {f}" for f in found]
        seal = repo / "schemas" / "shared" / "SHA256SUMS"
        copies[me] = seal.read_text() if seal.exists() else None
    if len(set(copies.values())) > 1:
        bad.append(f"the products have different contracts: {', '.join(copies)}")
    for line in bad:
        print(line)
    print(f"{len(bad)} problem(s) in {', '.join(copies)}")
    return 1 if bad else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
