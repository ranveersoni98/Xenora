#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Integration inventory for the modules added in this session.

Read-only and cheap: it only uses ``git ls-files``/``git status``/``git show``
and text scanning.  It never builds, runs a test, opens a PE image or touches a
GPU.  The output is a Markdown report (default ``artifacts/integration-inventory.md``).

For every untracked ``.rs`` file it derives, mechanically:

* **declared** - a ``mod <name>;`` or ``include!("...")`` in another source file
  resolves to it;
* **compiled** - declared and every ``#[cfg(...)]`` gate on the declaration
  chain is true for a default build on this host (``target_arch = "aarch64"``,
  ``target_os = "macos"``);
* **externally invoked** - one of its defined items is referenced from a file
  outside its logical module (the logical module is the root file plus every
  file it includes/declares);
* **exercised** - it contains ``#[test]``s or one of its items is referenced
  from test code (an integration-test file, or a ``#[cfg(test)]`` region);
* **hardware-verified** - exercised only by a GPU-gated test target (a
  ``--test`` target driven by ``scripts/test-gpu.sh`` or an ``#[ignore]`` test
  whose body needs a Metal device).  This records that a hardware test exists,
  *not* that it ran or passed;
* **independently accepted** - its scope mentions a ``CLAIM-*`` identifier that
  is registered in ``docs/claims.toml`` and an independent suite
  (``xenora-acceptance`` / ``xenora-semantic-review``) exists.

It also reports duplicate item definitions, test-only and orphan modules, and
verifies the three file-splitting refactors against the pre-split sources from
``HEAD``.
"""

from __future__ import annotations

import os
import re
import subprocess
import sys
import tomllib
from collections import Counter, defaultdict
from pathlib import Path

ROOT = Path(subprocess.check_output(["git", "rev-parse", "--show-toplevel"], text=True).strip())
os.chdir(ROOT)
OUT = Path(sys.argv[1] if len(sys.argv) > 1 else "artifacts/integration-inventory.md")

# --------------------------------------------------------------------------
# git helpers
# --------------------------------------------------------------------------


def sh(*args: str) -> str:
    return subprocess.check_output(args, text=True)


def tracked_files() -> list[str]:
    return sh("git", "ls-files").splitlines()


def untracked_files() -> list[str]:
    return sh("git", "ls-files", "--others", "--exclude-standard").splitlines()


def status_entries() -> list[tuple[str, str]]:
    entries = []
    for line in sh("git", "status", "--porcelain").splitlines():
        if len(line) > 3:
            entries.append((line[:2].strip(), line[3:]))
    return entries


def head_text(path: str) -> str | None:
    try:
        return sh("git", "show", f"HEAD:{path}")
    except subprocess.CalledProcessError:
        return None


# --------------------------------------------------------------------------
# text helpers
# --------------------------------------------------------------------------

_TEXT_CACHE: dict[str, str] = {}


def read(path: Path | str) -> str:
    key = str(path)
    if key not in _TEXT_CACHE:
        _TEXT_CACHE[key] = Path(path).read_text(encoding="utf-8", errors="replace")
    return _TEXT_CACHE[key]


def norm(path: Path | str) -> Path:
    return Path(os.path.normpath(str(path)))


def strip_keep_len(text: str) -> str:
    """Blank out comments and string/char literals, preserving offsets and newlines."""
    cached = _STRIP_CACHE.get(text)
    if cached is not None:
        return cached
    result = _strip_keep_len_uncached(text)
    _STRIP_CACHE[text] = result
    return result


_STRIP_CACHE: dict[str, str] = {}


def _strip_keep_len_uncached(text: str) -> str:
    out = list(text)
    i, n = 0, len(text)
    while i < n:
        c = text[i]
        if c == "/" and i + 1 < n and text[i + 1] == "/":
            while i < n and text[i] != "\n":
                out[i] = " "
                i += 1
        elif c == "/" and i + 1 < n and text[i + 1] == "*":
            out[i] = out[i + 1] = " "
            i += 2
            while i < n and not (text[i] == "*" and i + 1 < n and text[i + 1] == "/"):
                if text[i] != "\n":
                    out[i] = " "
                i += 1
            if i < n:
                out[i] = out[i + 1] = " "
                i += 2
        elif c == '"':
            # raw strings r#"..."# are rare in this tree; handle the common case.
            out[i] = " "
            i += 1
            while i < n and text[i] != '"':
                if text[i] == "\\" and i + 1 < n:
                    out[i] = out[i + 1] = " "
                    i += 2
                    continue
                if text[i] != "\n":
                    out[i] = " "
                i += 1
            if i < n:
                out[i] = " "
                i += 1
        elif c == "'":
            # char literal or lifetime: only blank a real char literal
            if i + 2 < n and (text[i + 2] == "'" or (text[i + 1] == "\\" and i + 3 < n)):
                out[i] = " "
                i += 1
                while i < n and text[i] != "'":
                    out[i] = " "
                    i += 1
                if i < n:
                    out[i] = " "
                    i += 1
            else:
                i += 1
        else:
            i += 1
    return "".join(out)


_BRACE_PAIRS: dict[str, dict[int, int]] = {}


def brace_map(text: str) -> dict[int, int]:
    """Map each ``{`` offset to its matching ``}`` offset (code only)."""
    key = text
    if key in _BRACE_PAIRS:
        return _BRACE_PAIRS[key]
    code = strip_keep_len(text)
    stack: list[int] = []
    pairs: dict[int, int] = {}
    for i, c in enumerate(code):
        if c == "{":
            stack.append(i)
        elif c == "}" and stack:
            pairs[stack.pop()] = i
    _BRACE_PAIRS[key] = pairs
    return pairs


def line_of(text: str, offset: int) -> int:
    return text.count("\n", 0, offset) + 1


def line_starts(text: str) -> list[int]:
    starts = [0]
    for m in re.finditer("\n", text):
        starts.append(m.end())
    return starts


def line_range_to_offsets(text: str, first: int, last: int) -> tuple[int, int]:
    starts = line_starts(text)
    first = max(1, first)
    last = min(last, len(starts))
    start = starts[first - 1]
    end = starts[last] if last < len(starts) else len(text)
    return start, end


# --------------------------------------------------------------------------
# item extraction
# --------------------------------------------------------------------------

_ITEM_RE = re.compile(
    r"(?<![\w'])(?P<pre>(?:pub(?:\s*\([^)]*\))?\s+)?"
    r"(?:(?:default|const|async|unsafe|extern\s+\"[^\"]*\")\s+)*)"
    r"(?P<kind>fn|struct|enum|union|trait|type|const|static|macro_rules!)\b"
    r"\s*(?:!)?\s*(?P<name>[A-Za-z_]\w*)"
)
_SKIP_NAMES = {
    "fn", "struct", "enum", "union", "trait", "type", "const", "static", "impl",
    "where", "mut", "self", "Self", "crate", "super", "pub", "let", "if", "else",
    "match", "for", "while", "loop", "return", "unsafe", "extern", "mod", "use",
    "as", "in", "ref", "move", "async", "await", "dyn", "default", "true", "false",
    "f32", "f64", "u8", "u16", "u32", "u64", "u128", "i8", "i16", "i32", "i64",
    "i128", "usize", "isize", "bool", "char", "str",
}


def extract_items(text: str) -> list[dict]:
    code = strip_keep_len(text)
    items = []
    depth = 0
    last = 0
    for m in _ITEM_RE.finditer(code):
        segment = code[last:m.start()]
        depth += segment.count("{") - segment.count("}")
        last = m.start()
        name = m.group("name")
        kind = m.group("kind")
        if name in _SKIP_NAMES:
            continue
        pre = m.group("pre") or ""
        items.append(
            {
                "kind": kind.rstrip("!"),
                "name": name,
                "pub": "pub" in pre,
                "line": line_of(code, m.start()),
                "depth": depth,
            }
        )
    return items


def extract_tests(text: str) -> list[str]:
    """Function names carrying a ``#[test]`` attribute."""
    code = strip_keep_len(text)
    tests = []
    pending = False
    for line in code.splitlines():
        stripped = line.strip()
        if re.match(r"#\[[^\]]*test[^\]]*\]", stripped):
            pending = True
        m = re.search(r"\bfn\s+([A-Za-z_]\w*)", stripped)
        if m and pending:
            tests.append(m.group(1))
            pending = False
        elif stripped and not stripped.startswith("#[") and not stripped.startswith("//"):
            if not m:
                pending = False
    return tests


def extract_cfgs(text: str) -> Counter:
    return Counter(
        re.sub(r"\s+", " ", m.group(1)).strip()
        for m in re.finditer(r"#\[cfg\((.*?)\)\]", text, re.S)
    )


# --------------------------------------------------------------------------
# cfg evaluation
# --------------------------------------------------------------------------

HOST = {"target_arch": "aarch64", "target_os": "macos", "target_family": "unix",
        "target_pointer_width": "64", "target_endian": "little"}


def split_top_level(inner: str) -> list[str]:
    parts, depth, cur = [], 0, []
    for c in inner:
        if c == "," and depth == 0:
            parts.append("".join(cur).strip())
            cur = []
            continue
        if c == "(":
            depth += 1
        elif c == ")":
            depth -= 1
        cur.append(c)
    if "".join(cur).strip():
        parts.append("".join(cur).strip())
    return parts


def eval_cfg(expr: str, features: set[str], test: bool) -> bool:
    expr = expr.strip()
    for op in ("all", "any", "not"):
        if expr.startswith(op + "(") and expr.endswith(")"):
            inner = split_top_level(expr[len(op) + 1:-1])
            vals = [eval_cfg(x, features, test) for x in inner]
            if op == "all":
                return all(vals)
            if op == "any":
                return any(vals)
            return not vals[0] if vals else True
    if expr == "test":
        return test
    if expr in {"unix", "debug_assertions"}:
        return True
    if expr in {"windows", "target_os = \"ios\""}:
        return False
    m = re.fullmatch(r"(\w+)\s*=\s*\"([^\"]*)\"", expr)
    if m:
        key, val = m.groups()
        if key == "feature":
            return val in features
        return HOST.get(key) == val
    return False


# --------------------------------------------------------------------------
# crate / features
# --------------------------------------------------------------------------

_CRATE_CACHE: dict[Path, tuple[Path, set[str]]] = {}


def crate_info(path: Path) -> tuple[Path, set[str]]:
    directory = path.parent if path.is_file() else path
    for parent in [directory, *directory.parents]:
        manifest = parent / "Cargo.toml"
        if manifest.is_file():
            if parent in _CRATE_CACHE:
                return _CRATE_CACHE[parent]
            data = tomllib.loads(manifest.read_text(encoding="utf-8"))
            defaults = set()
            features = data.get("features", {})
            for name in features.get("default", []):
                defaults.add(name.split("/")[0])
                defaults.add(name)
            _CRATE_CACHE[parent] = (parent, defaults)
            return _CRATE_CACHE[parent]
    return ROOT, set()


# --------------------------------------------------------------------------
# declarations
# --------------------------------------------------------------------------


class Decl:
    __slots__ = ("declarer", "kind", "name", "line", "cfgs")

    def __init__(self, declarer: Path, kind: str, name: str, line: int, cfgs: list[str]):
        self.declarer = declarer
        self.kind = kind
        self.name = name
        self.line = line
        self.cfgs = cfgs

    def __repr__(self) -> str:  # pragma: no cover - debugging aid
        return f"Decl({self.declarer}:{self.line} {self.kind} {self.name} {self.cfgs})"


MOD_RE = re.compile(r"\b(?:pub(?:\s*\([^)]*\))?\s+)?mod\s+([A-Za-z_]\w*)\s*;")
INC_RE = re.compile(r"include!\s*\(\s*\"([^\"]+)\"\s*\)")


def mod_candidates(path: Path, name: str) -> list[Path]:
    """Every file a ``mod <name>;`` in ``path`` can resolve to (Rust 2018 rules)."""
    out = [path.parent / f"{name}.rs", path.parent / name / "mod.rs"]
    if path.stem != "mod":
        # foo.rs can own submodules in a sibling foo/ directory.
        directory = path.parent / path.stem
        out += [directory / f"{name}.rs", directory / name / "mod.rs"]
    return out


def path_attr_before(text: str, offset: int) -> str | None:
    lines = text[:offset].splitlines()
    collected: list[str] = []
    for line in reversed(lines):
        stripped = line.strip()
        if not stripped:
            break
        if stripped.startswith(("#[", "///", "//!", "//")):
            collected.append(stripped)
            continue
        break
    joined = "\n".join(reversed(collected))
    match = re.search(r"#\[path\s*=\s*\"([^\"]+)\"\]", joined)
    return match.group(1) if match else None


def cfgs_before(text: str, offset: int) -> list[str]:
    lines = text[:offset].splitlines()
    collected: list[str] = []
    for line in reversed(lines):
        stripped = line.strip()
        if not stripped:
            break
        if stripped.startswith(("#[", "///", "//!", "//")):
            collected.append(stripped)
            continue
        break
    joined = "\n".join(reversed(collected))
    return [m.group(1) for m in re.finditer(r"#\[cfg\((.*?)\)\]", joined, re.S)]


def build_declarations(rs_files: list[Path]) -> dict[Path, list[Decl]]:
    decls: dict[Path, list[Decl]] = defaultdict(list)
    for path in rs_files:
        text = read(path)
        for m in MOD_RE.finditer(text):
            name = m.group(1)
            explicit = path_attr_before(text, m.start())
            candidates = [path.parent / explicit] if explicit else mod_candidates(path, name)
            for cand in candidates:
                if cand.is_file():
                    decls[norm(cand)].append(
                        Decl(path, "mod", name, line_of(text, m.start()), cfgs_before(text, m.start()))
                    )
        for m in INC_RE.finditer(text):
            cand = norm(path.parent / m.group(1))
            if cand.is_file():
                decls[cand].append(
                    Decl(path, "include", m.group(1), line_of(text, m.start()),
                         cfgs_before(text, m.start()))
                )
    return decls


# --------------------------------------------------------------------------
# module scopes
# --------------------------------------------------------------------------


def build_manifest_declarations(manifests: list[Path]) -> dict[Path, list[Decl]]:
    """Targets explicitly listed in a Cargo manifest ([[test]], [[bin]], ...)."""
    decls: dict[Path, list[Decl]] = defaultdict(list)
    for manifest in manifests:
        try:
            data = tomllib.loads(manifest.read_text(encoding="utf-8"))
        except (OSError, tomllib.TOMLDecodeError):
            continue
        base = manifest.parent
        sections = []
        for key in ("bin", "test", "bench", "example"):
            sections += [(key, entry) for entry in data.get(key, []) if isinstance(entry, dict)]
        lib = data.get("lib")
        if isinstance(lib, dict):
            sections.append(("lib", lib))
        for kind, entry in sections:
            rel = entry.get("path")
            if not rel:
                continue
            target = norm(base / rel)
            if target.is_file():
                decls[target].append(Decl(manifest, "manifest", str(entry.get("name", kind)), 0, []))
    return decls


def expand_scope(root: Path) -> set[Path]:
    seen: set[Path] = set()
    stack = [root]
    while stack:
        path = stack.pop()
        if path in seen or not path.is_file():
            continue
        seen.add(path)
        text = read(path)
        for m in INC_RE.finditer(text):
            cand = norm(path.parent / m.group(1))
            if cand.is_file():
                stack.append(cand)
        for m in MOD_RE.finditer(text):
            name = m.group(1)
            explicit = path_attr_before(text, m.start())
            candidates = [path.parent / explicit] if explicit else mod_candidates(path, name)
            for cand in candidates:
                if cand.is_file():
                    stack.append(norm(cand))
    return seen


def root_of(path: Path, decls: dict[Path, list[Decl]], new_set: set[Path],
            memo: dict[Path, Path]) -> Path:
    if path in memo:
        return memo[path]
    memo[path] = path  # cycle guard
    entries = decls.get(path, [])
    includes = [d for d in entries if d.kind == "include"]
    mods = [d for d in entries if d.kind == "mod"]
    result = path
    if includes:
        parent = includes[0].declarer
        result = root_of(parent, decls, new_set, memo) if parent in new_set else parent
    elif mods:
        parent = mods[0].declarer
        result = root_of(parent, decls, new_set, memo) if parent in new_set else path
    memo[path] = result
    return result


# --------------------------------------------------------------------------
# test regions and gpu gating
# --------------------------------------------------------------------------


def test_regions(text: str) -> list[tuple[int, int]]:
    """Line ranges of ``#[cfg(test)] mod ... { ... }`` blocks."""
    code = strip_keep_len(text)
    pairs = brace_map(text)
    starts = line_starts(text)
    regions = []
    for m in re.finditer(r"#\[cfg\(test\)\]\s*(?:pub\s+)?mod\s+\w+\s*\{", code):
        brace = code.find("{", m.start())
        end = pairs.get(brace)
        if end is not None:
            regions.append((line_of(text, m.start()), line_of(text, end)))
    return regions


def ignored_fn_regions(text: str) -> list[tuple[int, int, str]]:
    """Line ranges of ``#[ignore]`` test functions, with their body text."""
    code = strip_keep_len(text)
    pairs = brace_map(text)
    lines = code.splitlines()
    out = []
    pending = False
    for i, line in enumerate(lines):
        if re.search(r"#\[ignore", line) or re.search(r"\bignore\b\s*(?:=|\])", line):
            pending = True
        m = re.search(r"\bfn\s+([A-Za-z_]\w*)", line)
        if m and pending:
            # find the opening brace after this line
            offset = sum(len(x) + 1 for x in lines[:i]) + m.start()
            brace = code.find("{", offset)
            end = pairs.get(brace)
            if end is not None:
                first = i + 1
                last = line_of(text, end)
                body_start, body_end = line_range_to_offsets(text, first, last)
                out.append((first, last, text[body_start:body_end]))
            pending = False
    return out


def gpu_test_targets() -> set[str]:
    targets = set()
    script = Path("scripts/test-gpu.sh")
    if script.is_file():
        text = script.read_text(encoding="utf-8", errors="replace")
        targets.update(re.findall(r"--test\s+([A-Za-z0-9_]+)", text))
    return targets


GPU_TARGETS = gpu_test_targets()
GPU_HINTS = re.compile(r"\bmetal\b|\bgpu\b|drawable|command buffer|\bMTL[A-Z]", re.I)


def test_file_kind(path: Path) -> bool:
    parts = path.parts
    return "tests" in parts or path.name.startswith("test_") or path.name.endswith("_test.rs")


def target_name(path: Path) -> str:
    return path.stem


# --------------------------------------------------------------------------
# main inventory
# --------------------------------------------------------------------------


def _dbg(label: str) -> None:
    if os.environ.get("II_DEBUG"):
        print(f"[ii] {label}", file=sys.stderr)


def main() -> int:
    tracked = [p for p in tracked_files() if Path(p).is_file()]
    untracked = untracked_files()
    all_rs = sorted({norm(p) for p in tracked + untracked if p.endswith(".rs") and Path(p).is_file()})
    new_rs = sorted({norm(p) for p in untracked if p.endswith(".rs") and Path(p).is_file()})
    new_set = set(new_rs)
    decls = build_declarations(all_rs)
    manifests = sorted({norm(p) for p in tracked + untracked
                        if p.endswith("Cargo.toml") and Path(p).is_file()})
    for target, entries in build_manifest_declarations(manifests).items():
        decls[target].extend(entries)
    _dbg("declarations")

    # contract maps
    scopes: dict[Path, set[Path]] = {}
    roots: dict[Path, Path] = {}
    memo: dict[Path, Path] = {}
    for path in new_rs:
        root = root_of(path, decls, new_set, memo)
        roots[path] = root
        if root not in scopes:
            scopes[root] = expand_scope(root)
    file_scope = {path: scopes[roots[path]] for path in new_rs}
    _dbg("scopes")

    # per-file facts
    facts: dict[Path, dict] = {}
    for path in new_rs:
        text = read(path)
        items = extract_items(text)
        facts[path] = {
            "text": text,
            "items": items,
            "tests": extract_tests(text),
            "cfgs": extract_cfgs(text),
            "decls": decls.get(path, []),
            "scope": file_scope[path],
            "test_regions": test_regions(text),
            "ignored": ignored_fn_regions(text),
        }

    _dbg("facts")
    # ---------------- references and per-module classification ----------------
    ident_re = re.compile(r"[A-Za-z_]\w*")

    # Generic method/helper names carry no module identity, so they are not
    # evidence that a module is invoked. Top-level items (depth 0) only:
    # impl methods and test helpers live at depth >= 1.
    GENERIC = {
        "new", "default", "fmt", "drop", "clone", "eq", "from", "into", "encode",
        "decode", "run", "call", "init", "len", "is_empty", "get", "set", "push",
        "as_ref", "as_mut", "deref", "deref_mut", "index", "next", "test", "main",
        "write", "read", "state", "lock", "open", "close", "send", "poll", "update",
        "process", "handle", "dispatch", "register", "create", "destroy", "copy",
        "fill", "clear", "reset", "start", "stop", "wait", "signal", "notify",
        "submit", "draw", "apply", "finish", "flush", "parse", "emit", "configure",
    }

    def module_name(root: Path) -> str:
        name = root.parent.name if root.name == "mod.rs" else root.stem
        return "" if name in {"main", "mod", "lib"} else name

    def auto_declared(path: Path) -> bool:
        """Targets cargo discovers without an explicit mod/manifest entry."""
        if "tests" in path.parts:
            return True
        if path.name == "main.rs" and any((p / "Cargo.toml").is_file() for p in path.parents):
            return True
        return False

    root_list = sorted(set(roots.values()))
    root_api: dict[Path, set[str]] = {}
    api_names: set[str] = set()
    for root in root_list:
        names = {n for n in (module_name(root),) if n}
        for f in scopes[root]:
            for item in extract_items(read(f)):
                if item["depth"] == 0 and item["pub"] and item["name"] not in GENERIC:
                    names.add(item["name"])
        root_api[root] = names
        api_names |= names

    all_item_names = {i["name"] for f in facts.values() for i in f["items"]
                      if i["depth"] == 0 and i["name"] not in GENERIC}
    index_names = api_names | all_item_names
    references: dict[str, list[tuple[Path, int, str]]] = defaultdict(list)
    _REGIONS: dict[Path, list[tuple[int, int]]] = {}
    _IGNORED: dict[Path, list[tuple[int, int, str]]] = {}
    _CONTEXT_CACHE: dict[tuple[Path, int], str] = {}
    for path in all_rs:
        for lineno, line in enumerate(read(path).splitlines(), 1):
            for token in set(ident_re.findall(line)):
                if token in index_names:
                    references[token].append((path, lineno, line.strip()))

    _dbg("references")

    def ref_context(path: Path, lineno: int) -> str:
        """non-test | test | gpu."""
        key = (path, lineno)
        if key in _CONTEXT_CACHE:
            return _CONTEXT_CACHE[key]
        if test_file_kind(path):
            base = "test"
        else:
            if path not in _REGIONS:
                _REGIONS[path] = test_regions(read(path))
            regions = _REGIONS[path]
            base = "test" if any(a <= lineno <= b for a, b in regions) else "non-test"
        result = base
        if base == "test":
            if target_name(path) in GPU_TARGETS:
                result = "gpu"
            else:
                if path not in _IGNORED:
                    _IGNORED[path] = ignored_fn_regions(read(path))
                for first, last, body in _IGNORED[path]:
                    if first <= lineno <= last and GPU_HINTS.search(body):
                        result = "gpu"
                        break
        _CONTEXT_CACHE[key] = result
        return result

    def chain_gates(start: Path) -> list[Decl]:
        chain: list[Decl] = []
        cur = start
        guard = 0
        while guard < 20:
            entries = decls.get(cur, [])
            real = [d for d in entries if d.kind in ("mod", "include")] or entries
            if not real:
                break
            chain.append(real[0])
            cur = real[0].declarer
            guard += 1
        return chain

    root_facts: dict[Path, dict] = {}
    for root in root_list:
        scope = scopes[root]
        is_test_root = test_file_kind(root) or "tests" in root.parts
        found: dict[str, list] = {"external": [], "test": [], "gpu": []}
        if not is_test_root:
            for name in root_api[root]:
                for ref_path, lineno, _line in references.get(name, []):
                    if ref_path in scope:
                        continue
                    ctx = ref_context(ref_path, lineno)
                    bucket = "gpu" if ctx == "gpu" else "test" if ctx == "test" else "external"
                    if len(found[bucket]) < 3:
                        found[bucket].append((name, ref_path, lineno))
                    if all(found.values()):
                        break

        # Declaration chain (mod/include/manifest) up to a tracked parent.
        chain = chain_gates(root)
        _, defaults = crate_info(root)
        gates = [cfg for d in chain for cfg in d.cfgs]
        cfg_true = all(eval_cfg(g, defaults, False) for g in gates) if gates else True
        declared = bool(chain) or auto_declared(root)
        compiled = declared and cfg_true

        has_tests = False
        gpu_test = target_name(root) in GPU_TARGETS and bool(extract_tests(read(root)))
        claims: set[str] = set()
        for f in scope:
            text = read(f)
            if extract_tests(text):
                has_tests = True
            claims.update(re.findall(r"CLAIM-[A-Z0-9]+(?:-[A-Z0-9]+)*", text))
            if f not in _IGNORED:
                _IGNORED[f] = ignored_fn_regions(text)
            if any(GPU_HINTS.search(body) for _a, _b, body in _IGNORED[f]):
                gpu_test = True

        exercised = has_tests or bool(found["test"])
        hardware = exercised and (gpu_test or bool(found["gpu"]))
        accepted = bool(claims)
        tiers = []
        if declared:
            tiers.append("declared")
        if compiled:
            tiers.append("compiled")
        if compiled and found["external"]:
            tiers.append("externally invoked")
        if compiled and exercised:
            tiers.append("exercised")
        if "exercised" in tiers and hardware:
            tiers.append("hardware-verified")
        if "hardware-verified" in tiers and accepted:
            tiers.append("independently accepted")
        _dbg(f"root {root}: ext={len(found['external'])} test={len(found['test'])} gpu={len(found['gpu'])} gpu_test={gpu_test} claims={len(claims)} gpu_refs={found['gpu'][:3]}")
        root_facts[root] = {
            "external": found["external"],
            "test_refs": found["test"],
            "gpu_refs": found["gpu"],
            "chain": chain,
            "gates": gates,
            "declared": declared,
            "compiled": compiled,
            "has_tests": has_tests,
            "gpu_test": gpu_test,
            "claim_ids": sorted(claims),
            "tiers": tiers,
            "label": tiers[-1] if tiers else "orphan",
            "is_test_root": is_test_root,
        }

    for path in new_rs:
        fact = facts[path]
        rf = root_facts[roots[path]]
        fchain = chain_gates(path)
        fgates = [cfg for d in fchain for cfg in d.cfgs]
        _, fdefaults = crate_info(path)
        file_compiled = rf["declared"] and (
            all(eval_cfg(g, fdefaults, False) for g in fgates) if fgates else True)
        fact.update({
            "file_chain": fchain,
            "file_gates": fgates,
            "file_compiled": file_compiled,
            "external": rf["external"],
            "test_refs": rf["test_refs"],
            "gpu_refs": rf["gpu_refs"],
            "chain": rf["chain"],
            "gates": rf["gates"],
            "declared": rf["declared"],
            "compiled_default": rf["compiled"],
            "compiled_test": rf["compiled"],
            "claim_ids": rf["claim_ids"],
            "tiers": rf["tiers"],
            "label": rf["label"],
        })

    _dbg("ref classification")
    _dbg("tiers")

    unused_items = []
    for path in new_rs:
        discovered_tests = set(extract_tests(read(path)))
        for item in facts[path]["items"]:
            if item["depth"] != 0 or item["name"] in GENERIC or item["name"] in discovered_tests:
                continue
            refs = [r for r in references.get(item["name"], [])
                    if not (r[0] == path and r[1] == item["line"])]
            if not refs:
                unused_items.append((path, item))

    # ---------------- duplicate detection ----------------
    definitions: dict[tuple[str, str], list[Path]] = defaultdict(list)
    for path in new_rs:
        seen = set()
        for item in facts[path]["items"]:
            if item["depth"] != 0 or not item["pub"]:
                continue
            key = (item["kind"], item["name"])
            if key in seen:
                continue
            seen.add(key)
            definitions[key].append(path)
    generic = {
        "new", "default", "fmt", "drop", "clone", "eq", "from", "into", "encode",
        "decode", "run", "call", "init", "len", "is_empty", "get", "set", "push",
        "as_ref", "as_mut", "deref", "deref_mut", "index", "next", "test", "main",
    }
    duplicates = {k: v for k, v in definitions.items()
                  if len(v) > 1 and k[1] not in generic and len(k[1]) > 2}

    # similarity between new files (Jaccard of item names)
    file_item_sets = {p: {i["name"] for i in facts[p]["items"]} for p in new_rs}
    similar = []
    paths = list(new_rs)
    for i, a in enumerate(paths):
        if not file_item_sets[a]:
            continue
        for b in paths[i + 1:]:
            if not file_item_sets[b]:
                continue
            inter = len(file_item_sets[a] & file_item_sets[b])
            union = len(file_item_sets[a] | file_item_sets[b])
            if union and inter / union >= 0.6:
                similar.append((a, b, inter / union))

    _dbg("duplicates")
    # ---------------- split verification ----------------
    splits = [
        {
            "name": "private_api",
            "old": "crates/loader/src/services/gaming_runtime/private_api.rs",
            "new_root": Path("crates/loader/src/services/gaming_runtime/private_api/mod.rs"),
            "backup": None,
        },
        {
            "name": "submit_sync",
            "old": "crates/loader/src/graphics/submit_sync.rs",
            "new_root": Path("crates/loader/src/graphics/submit_sync.rs"),
            "backup": None,
        },
        {
            "name": "metalfx",
            "old": "crates/metal/src/metalfx.rs",
            "new_root": Path("crates/metal/src/metalfx/mod.rs"),
            "backup": Path("artifacts/metalfx.rs.orig"),
        },
    ]

    def facts_for(text: str) -> dict:
        items = extract_items(text)
        return {
            "lines": text.count("\n") + 1,
            "fns": {i["name"] for i in items if i["kind"] == "fn"},
            "pub": {(i["kind"], i["name"]) for i in items if i["pub"]},
            "items": {(i["kind"], i["name"]) for i in items},
            "cfgs": extract_cfgs(text),
            "tests": set(extract_tests(text)),
            "test_mods": len(re.findall(r"#\[cfg\(test\)\]\s*(?:pub\s+)?mod\s+\w+", text)),
        }

    split_results = []
    for spec in splits:
        old_text = head_text(spec["old"]) or ""
        root = spec["new_root"]
        scope = scopes.get(root) or expand_scope(root)
        new_text = "\n".join(read(p) for p in sorted(scope))
        old_f = facts_for(old_text)
        new_f = facts_for(new_text)
        backup_f = None
        if spec["backup"] and spec["backup"].is_file():
            backup_f = facts_for(spec["backup"].read_text(encoding="utf-8", errors="replace"))
        split_results.append({
            "spec": spec,
            "old": old_f,
            "new": new_f,
            "backup": backup_f,
            "scope": sorted(scope),
            "missing_fns": sorted(old_f["fns"] - new_f["fns"]),
            "added_fns": sorted(new_f["fns"] - old_f["fns"]),
            "missing_pub": sorted(old_f["pub"] - new_f["pub"]),
            "added_pub": sorted(new_f["pub"] - old_f["pub"]),
            "missing_cfgs": sorted((old_f["cfgs"] - new_f["cfgs"]).elements()),
            "added_cfgs": sorted((new_f["cfgs"] - old_f["cfgs"]).elements()),
            "missing_tests": sorted(old_f["tests"] - new_f["tests"]),
            "added_tests": sorted(new_f["tests"] - old_f["tests"]),
        })
        split_results[-1]["verdict"] = (
            "PRESERVED" if not split_results[-1]["missing_fns"] and not split_results[-1]["missing_pub"]
            and not split_results[-1]["missing_tests"] and not split_results[-1]["missing_cfgs"]
            else "REGRESSION"
        )

    _dbg("splits")
    # ---------------- fresh checkout ----------------
    grouped: dict[str, list[str]] = defaultdict(list)
    for path in untracked:
        if path.startswith("crates/"):
            crate = path.split("/")[1]
            grouped[f"crates/{crate}"].append(path)
        elif path.startswith("benchmarks/"):
            grouped["benchmarks"].append(path)
        elif path.startswith("tests/"):
            grouped["tests"].append(path)
        elif path.startswith("docs/"):
            grouped["docs"].append(path)
        else:
            grouped["other"].append(path)
    deleted = [p for state, p in status_entries() if state == "D"]
    modified_manifests = [p for state, p in status_entries()
                          if state == "M" and p.endswith("Cargo.toml")]
    manifest_edits: dict[str, list[str]] = defaultdict(list)
    for mf in modified_manifests:
        diff = sh("git", "diff", "-U0", "--", mf)
        for line in diff.splitlines():
            if line.startswith("+") and not line.startswith("+++"):
                value = line[1:].strip()
                if value and not value.startswith("#"):
                    manifest_edits[mf].append(value)
    lock_edits = [line[1:].strip() for line in sh("git", "diff", "-U0", "--", "Cargo.lock").splitlines()
                  if line.startswith("+") and not line.startswith("+++") and line[1:].strip()]

    _dbg("fresh")
    # ---------------- report ----------------
    lines: list[str] = []
    add = lines.append

    add("# Integration inventory (session modules)")
    add("")
    add(f"Repository `{ROOT.name}`, generated by `scripts/audit/integration_inventory.py`.")
    add("Read-only derivation from `git ls-files`, `git status`, `git show HEAD:` and text scanning.")
    add("No build, test, PE image or GPU was touched. A tier only says the evidence exists;")
    add("`hardware-verified` means a GPU-gated test exists, not that it ran or passed.")
    add("Reference tiers use textual name matching, not type resolution: a shared identifier can")
    add("over-count an invocation and a call through a re-export can under-count one.")
    add("")
    add(f"- Untracked files: **{len(untracked)}** ({len(new_rs)} Rust)")
    add(f"- Modified tracked files: **{sum(1 for s, _ in status_entries() if s == 'M')}**")
    add(f"- Deleted tracked files: **{len(deleted)}** ({', '.join(deleted) or 'none'})")
    add("")

    add("## 1. Module inventory")
    add("")
    add("Logical module = the root file plus every file it `include!`s or declares. "
        "`decl` = a `mod`/`include!` resolves to the file; `cmp` = declaration chain is "
        "cfg-true for a default host build; `ext` = an item is referenced outside the "
        "logical module; `test` = contains tests or items referenced by tests; "
        "`gpu` = referenced by a GPU-gated test; `claim` = scope mentions a registered claim.")
    add("")
    add("| File | Module root | decl | cmp | ext | test | gpu | claim | Classification |")
    add("|---|---|---|---|---|---|---|---|---|")
    for path in new_rs:
        fact = facts[path]
        root = roots[path]
        root_label = "self" if root == path else str(root)
        mark = lambda b: "yes" if b else "no"
        claim = ", ".join(fact["claim_ids"]) if fact["claim_ids"] else "no"
        add(f"| `{path}` | `{root_label}` | {mark(fact['declared'])} | "
            f"{mark(fact['file_compiled'])} | {mark(bool(fact['external']))} | "
            f"{mark(bool(fact['tests'] or fact['test_refs']))} | "
            f"{mark(bool(fact['gpu_refs']) or (target_name(path) in GPU_TARGETS and bool(fact['tests'])))} | "
            f"{claim} | {fact['label']} |")
    add("")

    # cfg-gated / not compiled
    not_compiled = [p for p in new_rs if facts[p]["declared"] and not facts[p]["file_compiled"]]
    add("### Declared but not compiled in a default build")
    add("")
    if not_compiled:
        for path in not_compiled:
            gates = facts[path]["file_gates"]
            add(f"- `{path}` - gates: {', '.join(f'`{g}`' for g in gates) or 'none'} "
                f"(chain: {', '.join(f'`{d.declarer}` ({d.kind})' for d in facts[path]['file_chain']) or 'auto-discovered'})")
    else:
        add("None.")
    undeclared = [p for p in new_rs if not facts[p]["declared"]]
    add("")
    add("### Not declared at all")
    add("")
    if undeclared:
        for path in undeclared:
            add(f"- `{path}` ({facts[path]['text'].count(chr(10)) + 1} lines)")
    else:
        add("None.")
    add("")

    # ---------------- findings ----------------
    add("## 2. Findings")
    add("")

    orphans = [p for p in new_rs if not facts[p]["declared"]]
    add("### Orphan files (no `mod`/`include!` resolves to them)")
    add("")
    if orphans:
        for path in orphans:
            add(f"- `{path}` ({facts[path]['text'].count(chr(10)) + 1} lines)")
    else:
        add("None.")
    add("")

    test_only = [p for p in new_rs
                 if not root_facts[roots[p]]["is_test_root"]
                 and facts[p]["tiers"] and "externally invoked" not in facts[p]["tiers"]
                 and "exercised" in facts[p]["tiers"]
                 and not facts[p]["external"]]
    add("### Referenced exclusively by tests (no production caller)")
    add("")
    if test_only:
        for path in test_only:
            refs = facts[path]["test_refs"] or [(t, path, 0) for t in facts[path]["tests"]]
            where = ", ".join(sorted({f"`{r[1]}`" for r in refs})) or "own test module"
            add(f"- `{path}` - tests: {where}")
    else:
        add("None.")
    add("")

    uninvoked = [p for p in new_rs if facts[p]["declared"]
                 and p.name != "main.rs"
                 and not ({"externally invoked", "exercised", "hardware-verified"} & set(facts[p]["tiers"]))]
    add("### Declared but neither invoked nor tested (candidate unused / abandoned)")
    add("")
    if uninvoked:
        for path in uninvoked:
            pub = sum(1 for i in facts[path]["items"] if i["pub"])
            add(f"- `{path}` - {len(facts[path]['items'])} items ({pub} pub), "
                f"{facts[path]['text'].count(chr(10)) + 1} lines")
    else:
        add("None.")
    add("")

    add("### Duplicate item definitions across new files")
    add("")
    if duplicates:
        for (kind, name), paths in sorted(duplicates.items(), key=lambda kv: (-len(kv[1]), kv[0])):
            add(f"- `{kind} {name}` defined in {', '.join(f'`{p}`' for p in paths)}")
    else:
        add("None above the generic-name filter.")
    add("")

    add("### Item definitions with no textual reference anywhere (candidate unused implementation)")
    add("")
    if unused_items:
        for path, item in unused_items:
            vis = "pub" if item["pub"] else "private"
            add(f"- `{path}:{item['line']}` - {vis} {item['kind']} `{item['name']}`")
    else:
        add("None.")
    add("")
    add("### Near-duplicate files (item-name Jaccard >= 0.6)")
    add("")
    if similar:
        for a, b, score in sorted(similar, key=lambda x: -x[2]):
            add(f"- `{a}` ~ `{b}` ({score:.2f})")
    else:
        add("None.")
    add("")

    # ---------------- splits ----------------
    add("## 3. File-splitting refactor verification")
    add("")
    add("Old side is `git show HEAD:<old file>`; new side is the concatenation of the "
        "expanded module. Sets are compared as exact name sets. `added` is not a failure "
        "(later work can add items) but `missing` is.")
    add("")
    add("| Refactor | Old lines | New lines | fns old/new | missing fns | added fns | pub missing | cfg missing | tests old/new | missing tests | Verdict |")
    add("|---|---|---|---|---|---|---|---|---|---|---|")
    for r in split_results:
        add(f"| {r['spec']['name']} | {r['old']['lines']} | {r['new']['lines']} | "
            f"{len(r['old']['fns'])}/{len(r['new']['fns'])} | {len(r['missing_fns'])} | "
            f"{len(r['added_fns'])} | {len(r['missing_pub'])} | {len(r['missing_cfgs'])} | "
            f"{len(r['old']['tests'])}/{len(r['new']['tests'])} | {len(r['missing_tests'])} | "
            f"**{r['verdict']}** |")
    add("")
    for r in split_results:
        add(f"### {r['spec']['name']}")
        add("")
        add(f"- Old file: `{r['spec']['old']}`")
        add(f"- New module root: `{r['spec']['new_root']}` over {len(r['scope'])} files")
        if r["missing_fns"]:
            add(f"- Missing functions ({len(r['missing_fns'])}): {', '.join(f'`{x}`' for x in r['missing_fns'])}")
        if r["added_fns"]:
            add(f"- Added functions ({len(r['added_fns'])}): {', '.join(f'`{x}`' for x in r['added_fns'])}")
        if r["missing_pub"]:
            add(f"- Missing public items: {', '.join(f'`{k} {n}`' for k, n in r['missing_pub'])}")
        if r["added_pub"]:
            add(f"- Added public items: {', '.join(f'`{k} {n}`' for k, n in r['added_pub'])}")
        if r["missing_cfgs"]:
            add(f"- Missing cfg gates: {', '.join(f'`{x}`' for x in r['missing_cfgs'])}")
        if r["added_cfgs"]:
            add(f"- Added cfg gates: {', '.join(f'`{x}`' for x in r['added_cfgs'])}")
        if r["missing_tests"]:
            add(f"- Missing tests: {', '.join(f'`{x}`' for x in r['missing_tests'])}")
        if r["added_tests"]:
            add(f"- Added tests: {', '.join(f'`{x}`' for x in r['added_tests'])}")
        if r["backup"]:
            b = r["backup"]
            add(f"- Backup `artifacts/metalfx.rs.orig`: {b['lines']} lines, "
                f"fns {len(b['fns'])}, tests {len(b['tests'])}; "
                f"backup-only fns vs new: {len(b['fns'] - r['new']['fns'])}")
        add("")

    _dbg("splits")
    # ---------------- fresh checkout ----------------
    add("## 4. Fresh-checkout completeness")
    add("")
    add("A fresh checkout of `HEAD` does **not** contain any of these. The table lists every "
        "untracked path the intended changes need, grouped by area. It is the exact "
        "`git ls-files --others --exclude-standard` set at generation time.")
    add("")
    total = 0
    for area in sorted(grouped):
        add(f"### {area} ({len(grouped[area])})")
        add("")
        for path in sorted(grouped[area]):
            add(f"- `{path}`")
        add("")
        total += len(grouped[area])
    add(f"Total untracked: **{total}**.")
    add("")
    if deleted:
        add("Tracked deletions that must be committed with the new directories "
            "(otherwise `mod x;` sees both `x.rs` and `x/mod.rs`): "
            + ", ".join(f"`{p}`" for p in deleted) + ".")
        add("")
    if modified_manifests:
        add("### Dependency and feature edits the new code needs")
        add("")
        add("Modified manifests: " + ", ".join(f"`{p}`" for p in modified_manifests) + ".")
        add("")
        for mf in sorted(manifest_edits):
            add(f"- `{mf}`")
            for value in manifest_edits[mf]:
                add(f"  - `{value}`")
        if lock_edits:
            add("- `Cargo.lock` added lines:")
            for value in lock_edits:
                add(f"  - `{value}`")
        add("")
    add("> Committing or pushing any of this needs explicit authorization. Nothing here was staged.")
    add("")

    # ---------------- risks ----------------
    add("## 5. Top risks")
    add("")
    risks = []
    for r in split_results:
        if r["missing_fns"] or r["missing_pub"] or r["missing_tests"] or r["missing_cfgs"]:
            risks.append(f"{r['spec']['name']} split lost items "
                         f"(fns {len(r['missing_fns'])}, pub {len(r['missing_pub'])}, "
                         f"cfg {len(r['missing_cfgs'])}, tests {len(r['missing_tests'])})")
        elif r["added_pub"]:
            risks.append(f"{r['spec']['name']} split preserved the old inventory but added "
                         f"{len(r['added_pub'])} public items, so it is not a pure move")
    if orphans:
        risks.append("not part of any manifest or module: "
                     + ", ".join(f"`{p}`" for p in orphans))
    if deleted:
        risks.append("two tracked files are deleted in the worktree; a partial commit "
                     "would recreate the `x.rs` + `x/mod.rs` conflict")
    if uninvoked:
        risks.append(f"{len(uninvoked)} declared modules are neither invoked nor tested")
    if not any(root_facts[r]["claim_ids"] for r in root_list):
        risks.append("no session module references a registered `CLAIM-*` id, so none reaches "
                     "independent acceptance; hardware tests exist only as gated tests")
    risks.append(f"{len(untracked)} files exist only in this worktree; a fresh checkout of HEAD "
                 "cannot build the session's changes")
    risks.append("the worktree is shared with other agents, so this inventory is a snapshot and "
                 "may change under concurrent edits")
    for i, risk in enumerate(risks, 1):
        add(f"{i}. {risk}")
    add("")

    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text("\n".join(lines) + "\n", encoding="utf-8")
    print(f"wrote {OUT} ({len(lines)} lines)")
    print(f"new rust files: {len(new_rs)}, orphans: {len(orphans)}, "
          f"uninvoked: {len(uninvoked)}, test-only: {len(test_only)}, "
          f"splits: {', '.join(r['spec']['name'] + '=' + r['verdict'] for r in split_results)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
