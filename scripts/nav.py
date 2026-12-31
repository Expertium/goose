#!/usr/bin/env python3
"""On-demand symbol navigation for the Goose repo (stdlib only)."""
from __future__ import annotations
import argparse
import os
import re
import stat
import subprocess
import sys
EXTENSIONS = (".rs", ".ts", ".tsx", ".py")
SKIP_DIRS = {"node_modules", "target", "dist", "build", ".git", "coverage"}
RUST_ID = r"(?:r#)?[A-Za-z_]\w*"
RUST_FN = re.compile(
    rf"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:(?:const|async|unsafe|extern(?:\s+\"[^\"]*\")?)\s+)*fn\s+({RUST_ID})"
)
RUST_ITEM = re.compile(
    rf"^\s*(?:pub(?:\([^)]*\))?\s+)?"
    rf"(?P<kind>(?:unsafe\s+)?trait|struct|enum|type|const(?!\s+(?:unsafe\s+)?fn\b)|static(?:\s+mut)?|mod)"
    rf"\s+(?P<name>{RUST_ID})"
)
RUST_IMPL_HEAD = re.compile(r"^\s*(?:unsafe\s+)?impl\b(.*)$")
RUST_MACRO = re.compile(rf"^\s*macro_rules!\s+({RUST_ID})")
RUST_TEST_ATTR = re.compile(r"#\[(?:tokio::|async_std::)?test\b")
RUST_ATTR_PREFIX = re.compile(r"^\s*(?:#!?\[[^\]]*\]\s*)+")
RUST_CHAR_LITERAL = re.compile(r"'(?:\\(?:u\{[0-9A-Fa-f_]+\}|x[0-9A-Fa-f]{2}|.)|[^'\\])'")
PY_DEF = re.compile(r"^\s*(?:async\s+)?def\s+([A-Za-z_]\w*)")
PY_CLASS = re.compile(r"^\s*class\s+([A-Za-z_]\w*)")
TS_TOP = re.compile(
    r"^(?:export\s+)?(?:default\s+)?(?:declare\s+)?(?:abstract\s+)?(?:async\s+)?"
    r"(function|class|interface|type|(?:const\s+)?enum|const|let|var|namespace)\s+([A-Za-z_$][\w$]*)"
)
TS_MEMBER_HEAD = re.compile(
    r"^\s*(?:(?:public|private|protected|static|readonly|override|abstract)\s+)*"
    r"(?:async\s+)?(?:get\s+|set\s+)?([A-Za-z_$][\w$]*)\s*"
)
TS_KEYWORDS = {
    "if", "for", "while", "switch", "catch", "function", "return", "new", "typeof",
    "await", "super", "import", "export", "else", "do", "try", "throw", "case",
    "default", "delete", "void", "yield",
}
TS_GENERIC_START = re.compile(r"<[A-Za-z_$][\w$]*\s*(?:,|extends(?![=\w]))")
REGEX_PREFIX_CHARS = set("([{:;,=!?&|+-*%^~<>")
REGEX_PREFIX_WORDS = {
    "return", "case", "throw", "typeof", "instanceof", "in", "of", "yield",
    "await", "new", "delete", "void", "else", "do",
}

def sanitize_text(text: str) -> str:
    """Escape control characters so repository text cannot inject terminal escapes."""
    def clean(ch: str) -> str:
        if ch == "\t" or (ch.isprintable() and ch not in "\r\n\x85\u2028\u2029"):
            return ch
        code = ord(ch)
        return f"\\x{code:02x}" if code <= 0xFF else f"\\u{code:04x}" if code <= 0xFFFF else f"\\U{code:08x}"
    return "".join(clean(ch) for ch in str(text))

def repo_root() -> str:
    try:
        out = subprocess.check_output(["git", "rev-parse", "--show-toplevel"], stderr=subprocess.DEVNULL)
        return os.path.realpath(out.decode(errors="replace").strip())
    except Exception:
        return os.path.realpath(os.getcwd())

def inside_root(root: str, path: str) -> bool:
    try:
        root_real = os.path.realpath(root)
        return os.path.normcase(os.path.commonpath([root_real, os.path.realpath(path)])) == os.path.normcase(root_real)
    except ValueError:
        return False

def regular_file(path: str) -> bool:
    try:
        return stat.S_ISREG(os.lstat(path).st_mode)
    except OSError:
        return False

def resolved_tracked_path(root: str, rel: str) -> str | None:
    full = os.path.join(root, rel)
    if not regular_file(full) or not inside_root(root, full):
        return None
    return os.path.realpath(full)

def tracked_files(root: str) -> list[str]:
    try:
        out = subprocess.check_output(["git", "ls-files", "-z"], cwd=root, stderr=subprocess.DEVNULL)
        files = [p for p in out.decode(errors="replace").split("\0") if p]
    except Exception:
        files = []
        for dirpath, dirnames, filenames in os.walk(root):
            dirnames[:] = [d for d in dirnames if d not in SKIP_DIRS]
            for name in filenames:
                files.append(os.path.relpath(os.path.join(dirpath, name), root).replace("\\", "/"))
    return [p for p in files if p.endswith(EXTENSIONS)
            and not any(part in SKIP_DIRS for part in p.split("/"))
            and resolved_tracked_path(root, p) is not None]

def word_pattern(name: str) -> re.Pattern[str]:
    return re.compile(r"(?<![A-Za-z0-9_$])" + re.escape(name) + r"(?![A-Za-z0-9_$])")

def closing_quote_on_line(line: str, start: int, quote: str) -> int | None:
    i = start
    while i < len(line):
        if line[i] == "\\":
            i += 2
        elif line[i] == quote:
            return i
        else:
            i += 1
    return None

def skip_braced_expression(line: str, start: int) -> int | None:
    depth, i, n = 1, start, len(line)
    while i < n:
        if line.startswith("/*", i):
            end = line.find("*/", i + 2)
            if end < 0:
                return None
            i = end + 2; continue
        if line.startswith("//", i):
            return None
        ch = line[i]
        if ch == "`":
            i = template_end_on_line(line, i + 1)
            if i is None:
                return None
            continue
        if ch in "'\"":
            end = closing_quote_on_line(line, i + 1, ch)
            if end is None:
                return None
            i = end + 1; continue
        depth += 1 if ch == "{" else -1 if ch == "}" else 0
        if ch == "}" and depth == 0:
            return i + 1
        i += 1
    return None

def template_end_on_line(line: str, start: int) -> int | None:
    i = start
    while i < len(line):
        if line[i] == "\\":
            i += 2
        elif line[i] == "`":
            return i
        elif line.startswith("${", i):
            i = skip_braced_expression(line, i + 2)
            if i is None:
                return None
        else:
            i += 1
    return None

def template_open_expr(line: str, start: int) -> bool:
    i = start
    while i < len(line):
        if line[i] == "\\":
            i += 2
        elif line[i] == "`":
            return False
        elif line.startswith("${", i):
            end = skip_braced_expression(line, i + 2)
            if end is None:
                return True
            i = end
        else:
            i += 1
    return False

def closes_control_header(text: str) -> bool:
    depth = 0
    for i in range(len(text) - 1, -1, -1):
        if text[i] == ")":
            depth += 1
        elif text[i] == "(":
            depth -= 1
            if depth == 0:
                end = i
                while end > 0 and text[end - 1].isspace():
                    end -= 1
                start = end
                while start > 0 and (text[start - 1].isalnum() or text[start - 1] in "_$"):
                    start -= 1
                return text[start:end] in {"if", "while", "for", "with", "switch"}
    return False

def can_start_regex(cleaned: str) -> bool:
    text = cleaned.rstrip()
    if not text:
        return True
    last = text[-1]
    if last == "<":
        return False
    if last in "+-" and len(text) > 1 and text[-2] == last:
        return False
    if last in REGEX_PREFIX_CHARS:
        return True
    if last == ")":
        return closes_control_header(text)
    if last.isalnum() or last in "_$":
        j = len(text)
        while j > 0 and (text[j - 1].isalnum() or text[j - 1] in "_$"):
            j -= 1
        return text[j:] in REGEX_PREFIX_WORDS
    return False

def skip_regex_literal(line: str, start: int) -> int:
    i, in_class = start, False
    while i < len(line):
        if line[i] == "\\":
            i += 2
        elif line[i] == "[":
            in_class = True
        elif line[i] == "]":
            in_class = False
        elif line[i] == "/" and not in_class:
            return i + 1
        else:
            i += 1
    return len(line)

def new_ts_state(jsx: bool = True) -> dict:
    return {"block_comment": False, "quote": None, "tpl_expr": [], "jsx_stack": [], "tag": None,
             "jsx": jsx, "jsx_expr": 0, "generic_angle": 0, "generic_braces": 0, "generic_lines": 0}

def scan_js_expression(line: str, i: int, state: dict, depth: int) -> tuple[int, int]:
    """Scan a JS expression from inside its opening brace to the matching close."""
    n = len(line)
    code = ["{"]
    while i < n:
        ch = line[i]
        if state["block_comment"]:
            if line.startswith("*/", i): state["block_comment"] = False; i += 2
            else: i += 1
            continue
        if line.startswith("//", i): break
        if line.startswith("/*", i):
            state["block_comment"] = True; i += 2; continue
        if ch == "`":
            end = template_end_on_line(line, i + 1)
            if end is None:
                state["quote"] = "`"
                return n, depth
            i = end + 1; code.append(" "); continue
        if ch in "'\"":
            end = closing_quote_on_line(line, i + 1, ch)
            if end is None:
                state["quote"] = ch
                return n, depth
            i = end + 1; code.append(" "); continue
        if ch == "/" and can_start_regex("".join(code)):
            i = skip_regex_literal(line, i + 1); code.append(" "); continue
        if ch == "{": depth += 1
        elif ch == "}":
            depth -= 1
            if depth == 0: return i + 1, 0
        code.append(ch); i += 1
    return n, depth

def ts_member_name(cleaned: str) -> str | None:
    m = TS_MEMBER_HEAD.match(cleaned)
    if not m or m.group(1) in TS_KEYWORDS:
        return None
    i = m.end()
    if i < len(cleaned) and cleaned[i] == "<":
        end = skip_angle_group(cleaned, i)
        if end == -2:
            return m.group(1)
        if end < 0:
            return None
        i = end
        while i < len(cleaned) and cleaned[i].isspace(): i += 1
    return m.group(1) if i < len(cleaned) and cleaned[i] == "(" else None

def make_jsx_tag(name: str, closing: bool) -> dict:
    return {"name": name, "closing": closing, "brace": 0, "quote": None, "self_closing": False}

def is_jsx_name_start(ch: str) -> bool:
    return ch.isalpha() or ch in "_$"

def jsx_starts_after(cleaned: str, next_ch: str) -> bool:
    if not (is_jsx_name_start(next_ch) or next_ch == ">"):
        return False
    text = cleaned.rstrip()
    if not text:
        return True
    last = text[-1]
    if last in "=(,?:{[;&|!>":
        return True
    if last.isalnum() or last in "_$":
        j = len(text)
        while j > 0 and (text[j - 1].isalnum() or text[j - 1] in "_$"):
            j -= 1
        return text[j:] in {"return", "yield", "await", "case", "else", "do"}
    return False

def scan_generic_angle(line: str, i: int, state: dict, out: list[str]) -> int:
    depth, braces = state["generic_angle"], state["generic_braces"]
    n = len(line)
    while i < n and depth > 0:
        if line.startswith("//", i):
            out.append(" "); state["generic_angle"], state["generic_braces"] = depth, braces; return n
        if line.startswith("/*", i):
            end = line.find("*/", i + 2)
            if end < 0:
                state["block_comment"] = True; out.append(" ")
                state["generic_angle"], state["generic_braces"] = depth, braces; return n
            i = end + 2; out.append(" "); continue
        if line.startswith("=>", i) or line.startswith("->", i):
            out.append(line[i:i + 2]); i += 2; continue
        ch = line[i]
        if ch == "`" or ch in "'\"":
            end = template_end_on_line(line, i + 1) if ch == "`" else closing_quote_on_line(line, i + 1, ch)
            if end is None:
                state["quote"] = None if ch == "`" and template_open_expr(line, i + 1) else ch
                out.append(" ")
                if ch == "`" and state["quote"] is None:
                    state["tpl_expr"].append(1)
                state["generic_angle"], state["generic_braces"] = depth, braces; return n
            i = end + 1; out.append(" "); continue
        if ch == "<" and braces == 0: depth += 1
        elif ch == ">" and braces == 0:
            depth -= 1
            if depth == 0:
                out.append(ch); state["generic_angle"] = 0; state["generic_braces"] = 0; state["generic_lines"] = 0
                return i + 1
        elif ch == "{": braces += 1
        elif ch == "}": braces = max(0, braces - 1)
        elif ch == ";" and braces == 0:
            out.append(ch); state["generic_angle"] = 0; state["generic_braces"] = 0; state["generic_lines"] = 0
            return i + 1
        out.append(ch); i += 1
    state["generic_angle"], state["generic_braces"] = depth, braces
    return i

def start_jsx_tag(line: str, index: int, closing: bool) -> tuple[int, dict]:
    start = index + (2 if closing else 1)
    end = start
    while end < len(line) and (line[end].isalnum() or line[end] in "_.:-$"):
        end += 1
    return end, make_jsx_tag(line[start:end], closing)

def strip_ts_line(line: str, state: dict) -> str:
    """Remove strings, regexes, comments and JSX text while preserving code braces."""
    if not line.strip() and state["generic_angle"] and not (state["quote"] or state["block_comment"] or state["tpl_expr"]):
        state["generic_lines"] += 1
        return ""
    out: list[str] = []
    i, n = 0, len(line)
    while i < n:
        ch = line[i]
        quote = state["quote"]
        if quote:
            if ch == "\\":
                i += 2
            elif quote == "`" and line.startswith("${", i):
                state["quote"] = None; state["tpl_expr"].append(1); out.append(" "); i += 2
            else:
                if ch == quote:
                    state["quote"] = None; out.append(" ")
                i += 1
            continue
        if state["block_comment"]:
            if line.startswith("*/", i):
                state["block_comment"] = False; out.append(" "); i += 2
            else:
                i += 1
            continue
        tag = state["tag"]
        if state["tpl_expr"] and (state["jsx_expr"] > 0 or state["generic_angle"] or (tag is not None and tag["brace"] > 0)):
            i, state["tpl_expr"][-1] = scan_js_expression(line, i, state, state["tpl_expr"][-1])
            if state["tpl_expr"][-1] == 0:
                state["tpl_expr"].pop(); state["quote"] = "`"
            continue
        if state["generic_angle"]:
            if state["generic_lines"] < 20:
                state["generic_lines"] += 1
                i = scan_generic_angle(line, i, state, out); continue
            i = scan_generic_angle(line, i, state, out)
            if state["generic_angle"]:
                out.append("}" * state["generic_braces"])
                state["generic_angle"] = 0; state["generic_braces"] = 0; state["generic_lines"] = 0
            if i < n:
                continue
            break
        if state["jsx_expr"] > 0:
            i, state["jsx_expr"] = scan_js_expression(line, i, state, state["jsx_expr"])
            continue
        if tag is not None:
            if tag["quote"]:
                if ch == "\\":
                    i += 2
                else:
                    if ch == tag["quote"]:
                        tag["quote"] = None
                    i += 1
                continue
            if tag["brace"] > 0:
                i, tag["brace"] = scan_js_expression(line, i, state, tag["brace"]); continue
            if line.startswith("//", i):
                break
            if line.startswith("/*", i):
                state["block_comment"] = True; i += 2; continue
            if ch == "`" or ch in "'\"":
                end = template_end_on_line(line, i + 1) if ch == "`" else closing_quote_on_line(line, i + 1, ch)
                if end is None:
                    tag["quote"] = ch; i += 1
                else:
                    i = end + 1
                out.append(" "); continue
            if ch == "{":
                tag["brace"] = 1; i += 1; continue
            if ch == ">":
                if tag["closing"]:
                    if state["jsx_stack"]:
                        state["jsx_stack"].pop()
                elif not tag["self_closing"]:
                    state["jsx_stack"].append(tag["name"])
                state["tag"] = None; out.append(" "); i += 1; continue
            if ch == "/" and i + 1 < n and line[i + 1] == ">":
                tag["self_closing"] = True; out.append(" "); i += 1; continue
            i += 1; continue
        if state["jsx_stack"]:
            if ch == "<" and i + 1 < n:
                nxt = line[i + 1]
                if nxt == "/" and (i + 2 >= n or line[i + 2] in ">" or is_jsx_name_start(line[i + 2])):
                    i, state["tag"] = start_jsx_tag(line, i, True); continue
                if is_jsx_name_start(nxt) or nxt == ">":
                    i, state["tag"] = start_jsx_tag(line, i, False); continue
            if ch == "{":
                state["jsx_expr"] = 1; i += 1; continue
            i += 1; continue
        if line.startswith("//", i):
            break
        if line.startswith("/*", i):
            state["block_comment"] = True; out.append(" "); i += 2; continue
        if ch == "/" and can_start_regex("".join(out)):
            i = skip_regex_literal(line, i + 1); out.append(" "); continue
        if ch == "<" and i + 1 < n and jsx_starts_after("".join(out), line[i + 1]):
            end = skip_angle_group(line, i)
            if end == -2 and TS_GENERIC_START.match(line, i):
                out.append("<"); state["generic_angle"] = 1; state["generic_braces"] = 0; state["generic_lines"] = 0
                i = scan_generic_angle(line, i + 1, state, out); continue
            if state["jsx"] and (end < 0 or not line[end:].lstrip().startswith(("(", "=>"))):
                i, state["tag"] = start_jsx_tag(line, i, False); continue
        if ch == "`":
            state["quote"] = ch; out.append(" "); i += 1; continue
        if ch in "'\"":
            end = closing_quote_on_line(line, i + 1, ch)
            if end is None:
                state["quote"] = ch; out.append(" "); i = n
            else:
                i = end + 1; out.append(" ")
            continue
        if state["tpl_expr"] and ch in "{}":
            if ch == "{":
                state["tpl_expr"][-1] += 1; out.append(ch)
            else:
                state["tpl_expr"][-1] -= 1
                if state["tpl_expr"][-1] == 0:
                    state["tpl_expr"].pop(); state["quote"] = "`"; out.append(" ")
                else:
                    out.append(ch)
            i += 1; continue
        out.append(ch); i += 1
    return "".join(out)

def skip_angle_group(text: str, start: int) -> int:
    depth, braces, i = 0, 0, start
    while i < len(text):
        if text.startswith("->", i) or text.startswith("=>", i):
            i += 2
            continue
        ch = text[i]
        if ch == "{":
            braces += 1
        elif ch == "}":
            braces = max(0, braces - 1)
        elif braces == 0 and ch == "<":
            depth += 1
        elif braces == 0 and ch == ">":
            depth -= 1
            if depth == 0:
                return i + 1
        i += 1
    return -2 if depth > 0 else -1

def scan_angles(text: str, on_top_brace: str | None = None) -> tuple[int, int]:
    """Scan angle groups, optionally returning on a top-level brace or ' for '."""
    depth, braces, i = 0, 0, 0
    while i < len(text):
        if text.startswith("=>", i) or text.startswith("->", i):
            i += 2
            continue
        ch = text[i]
        if ch == "{":
            if depth == 0 and on_top_brace == "brace":
                return -1, i
            braces += 1
        elif ch == "}":
            braces = max(0, braces - 1)
        elif braces == 0 and ch == "<":
            depth += 1
        elif braces == 0 and ch == ">":
            depth = max(0, depth - 1)
        elif depth == 0 and braces == 0 and on_top_brace == "for":
            match = re.match(r"\s+for\s+", text[i:])
            if match:
                return -1, i + match.end()
        i += 1
    return depth, -1

def clean_impl_target(target: str) -> str:
    target = target.strip()
    while target.startswith("&"):
        target = target[1:].strip()
        if target.startswith("'"):
            parts = target.split(None, 1)
            target = parts[1] if len(parts) == 2 else ""
        if target.startswith("mut "):
            target = target[4:].strip()
    return target.strip()

def rust_impl_header_done(text: str) -> bool:
    return ";" in text or scan_angles(text, "brace")[1] >= 0

def parse_rust_impl(line: str) -> str | None:
    m = RUST_IMPL_HEAD.match(line)
    if not m:
        return None
    rest = m.group(1).strip()
    if rest.startswith("<"):
        end = skip_angle_group(rest, 0)
        if end < 0:
            return None
        rest = rest[end:].strip()
    _, brace = scan_angles(rest, "brace")
    header = rest[:brace] if brace >= 0 else rest
    where = re.search(r"\s+where\s+", header)
    if where:
        header = header[:where.start()]
    header = header.strip()
    _, target = scan_angles(header, "for")
    if target >= 0:
        return clean_impl_target(header[target:]).removeprefix("r#") or None
    return clean_impl_target(header).removeprefix("r#") or None

def scan_class_body(cleaned: str, angle_depth: int) -> tuple[str, int]:
    """Find a class body brace while skipping generic/type argument braces."""
    _, pos = scan_angles(cleaned, "brace") if angle_depth == 0 else (angle_depth, -1)
    if pos >= 0:
        return "open", 0
    # Continue an angle group split across lines.
    depth, i = angle_depth, 0
    while i < len(cleaned):
        if cleaned.startswith("=>", i) or cleaned.startswith("->", i):
            i += 2
            continue
        ch = cleaned[i]
        if ch == "<":
            depth += 1
        elif ch == ">":
            depth = max(0, depth - 1)
        elif depth == 0:
            if ch == "{":
                return "open", depth
            if ch == ";":
                return "cancel", depth
        i += 1
    return "continue", depth

def new_rust_state() -> dict:
    return {"block_depth": 0, "in_string": False, "raw_delim": None}

def strip_rust_line(line: str, state: dict) -> str:
    """Remove Rust comments, strings and char literals enough to match declarations."""
    out: list[str] = []
    i, n = 0, len(line)
    while i < n:
        ch = line[i]
        raw = state["raw_delim"]
        if raw:
            end = line.find(raw, i)
            if end < 0:
                i = n
            else:
                state["raw_delim"] = None; out.append(" "); i = end + len(raw)
            continue
        if state["in_string"]:
            if ch == "\\":
                i += 2
            else:
                if ch == '"':
                    state["in_string"] = False; out.append(" ")
                i += 1
            continue
        if state["block_depth"] > 0:
            if line.startswith("/*", i):
                state["block_depth"] += 1; i += 2
            elif line.startswith("*/", i):
                state["block_depth"] -= 1; i += 2
                if state["block_depth"] == 0:
                    out.append(" ")
            else:
                i += 1
            continue
        if line.startswith("//", i):
            break
        if line.startswith("/*", i):
            state["block_depth"] = 1; out.append(" "); i += 2; continue
        if ch == "r" or (ch == "b" and i + 1 < n and line[i + 1] == "r"):
            j = i + (1 if ch == "r" else 2)
            while j < n and line[j] == "#":
                j += 1
            if j < n and line[j] == '"':
                delimiter = '"' + "#" * (j - i - (1 if ch == "r" else 2))
                end = line.find(delimiter, j + 1); out.append(" ")
                if end < 0:
                    state["raw_delim"] = delimiter; i = n
                else:
                    i = end + len(delimiter)
                continue
        if ch == "'":
            char_match = RUST_CHAR_LITERAL.match(line, i)
            if char_match:
                out.append(" "); i = char_match.end()
            else:
                out.append(ch); i += 1
            continue
        if ch == '"':
            state["in_string"] = True; out.append(" "); i += 1; continue
        out.append(ch); i += 1
    return "".join(out)

def strip_python_line(line: str, state: dict) -> str:
    """Remove Python comments and strings enough to match declarations."""
    out: list[str] = []
    i, n = 0, len(line)
    while i < n:
        quote = state["quote"]
        if quote:
            if line[i] == "\\":
                i += 2
            else:
                if line[i] == quote:
                    state["quote"] = None; out.append(" ")
                i += 1
            continue
        triple = state["triple"]
        if triple:
            while i < n and not line.startswith(triple, i):
                i += 2 if line[i] == "\\" else 1
            if i < n:
                state["triple"] = None; out.append(" "); i += 3
            else:
                i = n
            continue
        ch = line[i]
        if ch == "#":
            break
        if line.startswith('"""', i) or line.startswith("'''", i):
            state["triple"] = line[i : i + 3]; i += 3; continue
        if ch in "'\"":
            end = closing_quote_on_line(line, i + 1, ch)
            if end is None:
                state["quote"] = ch; out.append(" "); i = n
            else:
                out.append(" "); i = end + 1
            continue
        out.append(ch); i += 1
    return "".join(out)

def outline_lines(path: str, lines: list[str]) -> list[tuple[int, str, str]]:
    symbols: list[tuple[int, str, str]] = []
    if path.endswith(".rs"):
        pending_test = False
        state = new_rust_state()
        impl_lines: list[str] | None = None
        impl_start = 0
        for no, line in enumerate(lines, 1):
            code = strip_rust_line(line, state)
            if impl_lines is not None:
                impl_lines.append(code.strip())
                joined = " ".join(p for p in impl_lines if p)
                if rust_impl_header_done(joined) or len(impl_lines) >= 40:
                    name = parse_rust_impl(joined)
                    if name:
                        symbols.append((impl_start, "impl", name))
                    impl_lines = None
                continue
            attr_match = RUST_ATTR_PREFIX.match(code)
            attrs = attr_match.group(0) if attr_match else ""
            if RUST_TEST_ATTR.search(attrs):
                pending_test = True
            rest = code[attr_match.end():] if attr_match else code
            if not rest.strip():
                continue
            m = RUST_FN.match(rest)
            if m:
                name = m.group(1).removeprefix("r#")
                symbols.append((no, "test" if pending_test or name.startswith("test_") else "fn", name))
                pending_test = False; continue
            pending_test = False
            m = RUST_ITEM.match(rest)
            if m:
                symbols.append((no, m.group("kind").removeprefix("unsafe "), m.group("name").removeprefix("r#"))); continue
            if RUST_IMPL_HEAD.match(rest):
                impl_start, impl_lines = no, [rest.strip()]
                if rust_impl_header_done(rest):
                    name = parse_rust_impl(rest)
                    if name:
                        symbols.append((no, "impl", name))
                    impl_lines = None
                continue
            m = RUST_MACRO.match(rest)
            if m:
                symbols.append((no, "macro", m.group(1).removeprefix("r#")))
    elif path.endswith((".ts", ".tsx")):
        depth, class_depths, class_angle = 0, [], None
        state = new_ts_state(path.endswith(".tsx"))
        for no, line in enumerate(lines, 1):
            cleaned = strip_ts_line(line, state)
            top = TS_TOP.match(cleaned)
            if top:
                symbols.append((no, top.group(1), top.group(2)))
                if top.group(1) != "class":
                    class_angle = None
            elif class_depths and depth == class_depths[-1]:
                member = ts_member_name(cleaned)
                if member:
                    symbols.append((no, "method", member))
            while class_depths and depth < class_depths[-1]:
                class_depths.pop()
            if top and top.group(1) == "class":
                class_angle = 0
            if class_angle is not None:
                status, class_angle = scan_class_body(cleaned, class_angle)
                if status == "open":
                    class_depths.append(depth + 1); class_angle = None
                elif status == "cancel":
                    class_angle = None
            depth += cleaned.count("{") - cleaned.count("}")
    elif path.endswith(".py"):
        state = new_python_state()
        for no, line in enumerate(lines, 1):
            code = strip_python_line(line, state)
            m = PY_DEF.match(code)
            if m:
                name = m.group(1)
                symbols.append((no, "test" if name.startswith("test_") else "def", name))
                continue
            m = PY_CLASS.match(code)
            if m:
                symbols.append((no, "class", m.group(1)))
    return symbols

def new_python_state() -> dict:
    return {"triple": None, "quote": None}

def read_source_lines(root: str, rel: str) -> list[str]:
    full = resolved_tracked_path(root, rel)
    if full is None:
        return []
    try:
        with open(full, "r", encoding="utf-8", errors="replace") as handle:
            return handle.read().splitlines()
    except OSError:
        return []

def outline_file(root: str, rel: str) -> list[tuple[int, str, str]]:
    return outline_lines(rel, read_source_lines(root, rel))

def normalize_outline_target(root: str, raw_path: str) -> tuple[str | None, str | None]:
    candidate = raw_path if os.path.isabs(raw_path) else os.path.join(root, raw_path)
    if not inside_root(root, candidate):
        return None, f"path is outside the repository: {raw_path}"
    try:
        mode = os.lstat(candidate).st_mode
    except OSError:
        return None, f"no such file or directory: {raw_path}"
    if not (stat.S_ISREG(mode) or stat.S_ISDIR(mode)):
        return None, f"not a regular file or directory: {raw_path}"
    resolved = os.path.realpath(candidate)
    return os.path.relpath(resolved, root).replace("\\", "/"), None

def cmd_outline(args: argparse.Namespace) -> int:
    root = repo_root()
    rel, error = normalize_outline_target(root, args.path)
    if error or rel is None:
        print(f"nav: {sanitize_text(error or '')}", file=sys.stderr)
        return 1
    full = os.path.join(root, rel)
    tracked = tracked_files(root)
    if os.path.isdir(full):
        files = tracked if rel == "." else [p for p in tracked if p.startswith(rel + "/")]
    elif os.path.isfile(full):
        files = [rel] if rel in tracked else []
    else:
        print(f"nav: no such file or directory: {sanitize_text(args.path)}", file=sys.stderr)
        return 1
    if not files:
        print(f"nav: no matching source files in {sanitize_text(args.path)}", file=sys.stderr)
        return 1
    for rel_file in files:
        symbols = outline_file(root, rel_file)
        if args.count:
            print(f"{sanitize_text(rel_file)}\t{len(symbols)} symbols")
            continue
        for no, kind, name in symbols:
            print(f"{sanitize_text(rel_file)}:{no}: {sanitize_text(kind)} {sanitize_text(name)}")
    return 0

def search_word(root: str, name: str) -> list[tuple[str, int, str]]:
    pattern = word_pattern(name)
    hits: list[tuple[str, int, str]] = []
    for rel in tracked_files(root):
        full = resolved_tracked_path(root, rel)
        if full is None:
            continue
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
    name = args.name.removeprefix("r#")
    files = list(dict.fromkeys(rel for rel, _, _ in search_word(root, name)))
    findings = []
    for rel in files:
        for no, kind, symbol in outline_file(root, rel):
            if symbol == name:
                findings.append((rel, no, kind))
    if not findings:
        print(f"nav: no definitions for {sanitize_text(args.name)}", file=sys.stderr)
        return 1
    for rel, no, kind in findings:
        print(f"{sanitize_text(rel)}:{no}: {sanitize_text(kind)} {sanitize_text(args.name)}")
    return 0

def cmd_callers(args: argparse.Namespace) -> int:
    root = repo_root()
    name = args.name.removeprefix("r#")
    search_name = args.name if args.name.startswith("r#") else name
    pattern = word_pattern(name)
    definition_lines: dict[str, set[int]] = {}
    found = 0
    for rel, no, line in search_word(root, search_name):
        if rel not in definition_lines:
            definition_lines[rel] = {
                sym_no for sym_no, _, symbol in outline_file(root, rel) if symbol == name
            }
        if no in definition_lines[rel] and len(pattern.findall(line)) <= 1:
            continue
        text = line if args.full else (line[:140] + ("..." if len(line) > 140 else ""))
        print(f"{sanitize_text(rel)}:{no}: {sanitize_text(text)}")
        found += 1
        if args.limit and found >= args.limit:
            print(f"nav: stopped at --limit {args.limit}")
            break
    if not found:
        print(f"nav: no references for {sanitize_text(args.name)}", file=sys.stderr)
        return 1
    return 0

class SanitizedArgumentParser(argparse.ArgumentParser):
    def error(self, message: str) -> None:
        usage = sanitize_text(self.format_usage().rstrip("\n"))
        self.exit(2, f"{usage}\n{sanitize_text(self.prog)}: error: {sanitize_text(message)}\n")

def main() -> int:
    for stream in (sys.stdout, sys.stderr):
        if hasattr(stream, "reconfigure"):
            stream.reconfigure(encoding="utf-8", errors="replace")
    parser = SanitizedArgumentParser(prog="nav.py", description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True, parser_class=SanitizedArgumentParser)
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
