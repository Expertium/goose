#!/usr/bin/env python3
"""On-demand symbol navigation for the Goose repo (stdlib only)."""

from __future__ import annotations

import argparse
import os
import re
import subprocess
import sys

EXTENSIONS = (".rs", ".ts", ".tsx", ".py")
SKIP_DIRS = {"node_modules", "target", "dist", "build", ".git", "coverage"}

RUST_FN = re.compile(
    r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?fn\s+([A-Za-z_]\w*)"
)
RUST_ITEM = re.compile(
    r"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:struct|enum|trait|type|const|static|mod)\s+([A-Za-z_]\w*)"
)
RUST_IMPL = re.compile(r"^\s*impl(?:<[^>]*>)?\s+([\w:<>]+)(?:\s+for\s+([\w:<>]+))?")
RUST_MACRO = re.compile(r"^\s*macro_rules!\s+([A-Za-z_]\w*)")
RUST_TEST_ATTR = re.compile(r"^\s*#\[(?:tokio::|async_std::)?test\b")

PY_DEF = re.compile(r"^\s*(?:async\s+)?def\s+([A-Za-z_]\w*)")
PY_CLASS = re.compile(r"^\s*class\s+([A-Za-z_]\w*)")

TS_TOP = re.compile(
    r"^(?:export\s+)?(?:default\s+)?(?:declare\s+)?(?:abstract\s+)?"
    r"(?:async\s+)?(function|class|interface|type|enum|const|let|var|namespace)\s+([A-Za-z_$][\w$]*)"
)
TS_MEMBER = re.compile(
    r"^\s*(?:(?:public|private|protected|static|readonly|override|abstract)\s+)*"
    r"(?:async\s+)?(?:get\s+|set\s+)?([A-Za-z_$][\w$]*)\s*(?:<[^>]*>)?\("
)
TS_KEYWORDS = {
    "if", "for", "while", "switch", "catch", "function", "return", "new",
    "typeof", "await", "super", "import", "export", "else", "do", "try",
    "throw", "case", "default", "delete", "void", "yield",
}


def repo_root() -> str:
    try:
        out = subprocess.check_output(
            ["git", "rev-parse", "--show-toplevel"], stderr=subprocess.DEVNULL
        )
        return out.decode(errors="replace").strip()
    except Exception:
        return os.getcwd()


def tracked_files(root: str) -> list[str]:
    try:
        out = subprocess.check_output(
            ["git", "ls-files", "-z"], cwd=root, stderr=subprocess.DEVNULL
        )
        files = [p for p in out.decode(errors="replace").split("\0") if p]
    except Exception:
        files = []
        for dirpath, dirnames, filenames in os.walk(root):
            dirnames[:] = [d for d in dirnames if d not in SKIP_DIRS]
            for name in filenames:
                files.append(os.path.relpath(os.path.join(dirpath, name), root))
    return [
        p for p in files
        if p.endswith(EXTENSIONS) and not any(part in SKIP_DIRS for part in p.split("/"))
    ]


def strip_ts_line(line: str, in_block_comment: bool) -> tuple[str, bool]:
    """Remove strings and comments enough to count braces."""
    out = []
    i = 0
    n = len(line)
    quote = None
    while i < n:
        ch = line[i]
        if in_block_comment:
            if line.startswith("*/", i):
                in_block_comment = False
                i += 2
            else:
                i += 1
            continue
        if quote:
            if ch == "\\":
                i += 2
                continue
            if ch == quote:
                quote = None
            i += 1
            continue
        if line.startswith("//", i):
            break
        if line.startswith("/*", i):
            in_block_comment = True
            i += 2
            continue
        if ch in "'\"`":
            quote = ch
            i += 1
            continue
        out.append(ch)
        i += 1
    return "".join(out), in_block_comment


def outline_lines(path: str, lines: list[str]) -> list[tuple[int, str, str]]:
    symbols: list[tuple[int, str, str]] = []
    if path.endswith(".rs"):
        pending_test = False
        for no, line in enumerate(lines, 1):
            if RUST_TEST_ATTR.search(line):
                pending_test = True
                continue
            m = RUST_FN.match(line)
            if m:
                kind = "test" if pending_test or m.group(1).startswith("test_") else "fn"
                symbols.append((no, kind, m.group(1)))
                pending_test = False
                continue
            if line.strip() and not line.strip().startswith("#["):
                pending_test = False
            m = RUST_ITEM.match(line)
            if m:
                kind = line.strip().split()[0]
                if kind.startswith("pub"):
                    kind = line.strip().split()[1]
                symbols.append((no, kind, m.group(1)))
                continue
            m = RUST_IMPL.match(line)
            if m:
                name = m.group(2) or m.group(1)
                symbols.append((no, "impl", name))
                continue
            m = RUST_MACRO.match(line)
            if m:
                symbols.append((no, "macro", m.group(1)))
    elif path.endswith((".ts", ".tsx")):
        depth = 0
        class_depths: list[int] = []
        in_block = False
        for no, line in enumerate(lines, 1):
            top = TS_TOP.match(line)
            if top:
                symbols.append((no, top.group(1), top.group(2)))
            elif class_depths and depth == class_depths[-1]:
                member = TS_MEMBER.match(line)
                if member and member.group(1) not in TS_KEYWORDS:
                    symbols.append((no, "method", member.group(1)))
            cleaned, in_block = strip_ts_line(line, in_block)
            opens = cleaned.count("{")
            closes = cleaned.count("}")
            while class_depths and depth < class_depths[-1]:
                class_depths.pop()
            if top and top.group(1) == "class" and opens:
                class_depths.append(depth + 1)
            depth += opens - closes
    elif path.endswith(".py"):
        for no, line in enumerate(lines, 1):
            m = PY_DEF.match(line)
            if m:
                name = m.group(1)
                kind = "test" if name.startswith("test_") else "def"
                symbols.append((no, kind, name))
                continue
            m = PY_CLASS.match(line)
            if m:
                symbols.append((no, "class", m.group(1)))
    return symbols


def outline_file(root: str, rel: str) -> list[tuple[int, str, str]]:
    full = os.path.join(root, rel)
    try:
        with open(full, "r", encoding="utf-8", errors="replace") as handle:
            lines = handle.read().splitlines()
    except OSError:
        return []
    return outline_lines(rel, lines)


def definition_name(rel: str, line: str) -> tuple[str, str] | None:
    """Return (kind, name) when line defines a symbol."""
    if rel.endswith(".rs"):
        m = RUST_FN.match(line)
        if m:
            return ("fn", m.group(1))
        m = RUST_ITEM.match(line)
        if m:
            words = line.strip().split()
            kind = words[1] if words[0].startswith("pub") and len(words) > 1 else words[0]
            return (kind, m.group(1))
        m = RUST_MACRO.match(line)
        if m:
            return ("macro", m.group(1))
    elif rel.endswith((".ts", ".tsx")):
        m = TS_TOP.match(line)
        if m:
            return (m.group(1), m.group(2))
    elif rel.endswith(".py"):
        m = PY_DEF.match(line)
        if m:
            return ("def", m.group(1))
        m = PY_CLASS.match(line)
        if m:
            return ("class", m.group(1))
    return None


def cmd_outline(args: argparse.Namespace) -> int:
    root = repo_root()
    target = args.path.replace("\\", "/")
    if target.startswith("./"):
        target = target[2:]
    target = target.rstrip("/")
    full = os.path.join(root, target)
    files: list[str]
    if os.path.isdir(full):
        files = [p for p in tracked_files(root) if p.startswith(target.rstrip("/") + "/")]
    elif os.path.isfile(full):
        files = [target]
    else:
        files = [p for p in tracked_files(root) if target.lower() in p.lower()]
        if not files:
            print(f"nav: no matching files for {args.path}", file=sys.stderr)
            return 1
    for rel in files:
        symbols = outline_file(root, rel)
        if args.count:
            print(f"{rel}\t{len(symbols)} symbols")
            continue
        for no, kind, name in symbols:
            print(f"{rel}:{no}: {kind} {name}")
    return 0


def search_word(root: str, name: str) -> list[tuple[str, int, str]]:
    pattern = re.compile(r"\b" + re.escape(name) + r"\b")
    hits: list[tuple[str, int, str]] = []
    for rel in tracked_files(root):
        full = os.path.join(root, rel)
        try:
            with open(full, "r", encoding="utf-8", errors="replace") as handle:
                for no, line in enumerate(handle, 1):
                    if pattern.search(line):
                        hits.append((rel, no, line.strip()))
        except OSError:
            continue
    return hits


def cmd_symbol(args: argparse.Namespace) -> int:
    root = repo_root()
    found = 0
    for rel, no, line in search_word(root, args.name):
        definition = definition_name(rel, line)
        if definition and definition[1] == args.name:
            print(f"{rel}:{no}: {definition[0]} {definition[1]}")
            found += 1
    if not found:
        print(f"nav: no definitions for {args.name}", file=sys.stderr)
        return 1
    return 0


def cmd_callers(args: argparse.Namespace) -> int:
    root = repo_root()
    found = 0
    for rel, no, line in search_word(root, args.name):
        definition = definition_name(rel, line)
        if definition and definition[1] == args.name:
            continue
        text = line if args.full else (line[:140] + ("..." if len(line) > 140 else ""))
        print(f"{rel}:{no}: {text}")
        found += 1
        if args.limit and found >= args.limit:
            print(f"nav: stopped at --limit {args.limit}")
            break
    if not found:
        print(f"nav: no references for {args.name}", file=sys.stderr)
        return 1
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(prog="nav.py", description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    p_outline = sub.add_parser("outline", help="symbols with line numbers")
    p_outline.add_argument("path")
    p_outline.add_argument("--count", action="store_true")
    p_outline.set_defaults(func=cmd_outline)

    p_symbol = sub.add_parser("symbol", help="find definitions")
    p_symbol.add_argument("name")
    p_symbol.set_defaults(func=cmd_symbol)

    p_callers = sub.add_parser("callers", help="find references")
    p_callers.add_argument("name")
    p_callers.add_argument("--limit", type=int, default=200)
    p_callers.add_argument("--full", action="store_true")
    p_callers.set_defaults(func=cmd_callers)

    args = parser.parse_args()
    return args.func(args)


if __name__ == "__main__":
    raise SystemExit(main())
