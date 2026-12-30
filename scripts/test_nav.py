#!/usr/bin/env python3
"""Focused tests for scripts/nav.py (run: python3 scripts/test_nav.py)."""
from __future__ import annotations
import contextlib, io, os, stat, sys, tempfile, unittest
from argparse import Namespace
from pathlib import Path
from unittest import mock
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import nav

class NavTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = os.path.realpath(tmp.name)
    def write(self, rel: str, content: str) -> str:
        path = Path(self.root, rel)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")
        return rel
    def symbols(self, rel: str, lines: list[str]) -> set[tuple[str, str]]:
        return {(kind, name) for _, kind, name in nav.outline_lines(rel, lines)}
    def test_paths_tracked_files_and_mocked_symlinks(self) -> None:
        self.write("src/a.ts", "export class A {}\n"); self.write("node_modules/x.ts", "export const x = 1;\n")
        self.assertEqual(nav.normalize_outline_target(self.root, "."), (".", None))
        self.assertEqual(nav.normalize_outline_target(self.root, "src"), ("src", None))
        self.assertEqual(nav.normalize_outline_target(self.root, os.path.join(self.root, "src", "a.ts")), ("src/a.ts", None))
        self.assertIsNotNone(nav.normalize_outline_target(self.root, "missing.ts")[1])
        self.assertIsNotNone(nav.normalize_outline_target(self.root, os.path.dirname(self.root))[1])
        with mock.patch.object(nav.subprocess, "check_output", side_effect=OSError):
            self.assertEqual(nav.tracked_files(self.root), ["src/a.ts"])
        with mock.patch.object(nav.os, "lstat", return_value=mock.Mock(st_mode=stat.S_IFLNK | 0o777)):
            self.assertFalse(nav.regular_file(os.path.join(self.root, "src", "a.ts")))
            self.assertIsNone(nav.resolved_tracked_path(self.root, "src/a.ts"))
        outside = os.path.realpath(os.path.join(self.root, "..", "outside"))
        with mock.patch.object(nav.os, "lstat", return_value=mock.Mock(st_mode=stat.S_IFREG | 0o644)), mock.patch.object(
            nav.os.path, "realpath", side_effect=[self.root, outside]):
            self.assertIsNone(nav.resolved_tracked_path(self.root, "src/a.ts"))
    def test_rust_outline(self) -> None:
        source = ["pub const fn compute() {}", 'pub unsafe extern "C" fn ffi() {}', "pub static mut STATE: i32 = 0;",
            "fn r#match() {}", "unsafe trait Marker {}", "unsafe impl Send for Worker {}",
            "impl<'a> Holder<'a> {}", "impl<T> IntoVec<T> for &mut Vec<T> {}", "impl<T> Bag<{ N }> {", "    fn put() {}",
            "}", "impl<T> Bag<{", "    M", "}> {", "    fn put_multi() {}", "}", "impl<T> SomeTrait<T>", "    for SomeType<T>", "{", "    fn real() {}", "}",
            "impl<T> SomeTrait2<T>    for SomeType2<T> {", "}", "impl<T> SomeTrait3<T>    where T: Clone {", "}",
            "impl Foo<{ 1 < 2 }> {", "    fn inside() {}", "}",
            "#[inline] fn quick() {}", "#[test] fn test_inline() {}",
            "/* fn commented() {}", "impl Fake {}", "*/", 'const S: &str = "fn in_string()";',
            'let raw = r#"', "fn in_raw() {}", '"#;']
        expected = {("fn", "compute"), ("fn", "ffi"), ("static mut", "STATE"), ("fn", "match"), ("trait", "Marker"),
            ("impl", "Worker"), ("impl", "Holder<'a>"), ("impl", "Vec<T>"), ("impl", "Bag<{ N }>"),
            ("impl", "Bag<{ M }>"), ("impl", "SomeType<T>"), ("impl", "SomeType2<T>"), ("impl", "SomeTrait3<T>"),
            ("impl", "Foo<{ 1 < 2 }>"), ("fn", "inside"),
            ("fn", "put"), ("fn", "put_multi"), ("fn", "real"), ("fn", "quick"), ("test", "test_inline"),
            ("const", "S")}
        found = self.symbols("a.rs", source)
        self.assertTrue(expected <= found)
        self.assertFalse(any(name.endswith("<{") for kind, name in found if kind == "impl"))
        self.assertFalse(any(name in {"commented", "Fake", "in_string", "in_raw"} for _, name in found))
    def test_python_outline_skips_comments_and_triple_strings(self) -> None:
        source = ["# def commented(): pass", '"""', "def in_docstring():", '"""', 'cont = "foo\\',
            "def hidden_cont(): pass", '"', "def real(x='#'):", "    '''", "    class Hidden:", "    '''", "    return x",
            's = """a\\"""b"""', "def after_escaped(): pass", "class Visible:", "    def method(self):", "        pass"]
        found = self.symbols("a.py", source)
        self.assertTrue({("def", "real"), ("def", "after_escaped"), ("class", "Visible"), ("def", "method")} <= found)
        self.assertFalse(any(name in {"commented", "in_docstring", "Hidden", "hidden_cont"} for _, name in found))
    def test_ts_outline_comments_strings_templates_and_jsx(self) -> None:
        source = ["/*", "export class Commented {}", "*/", "const s = \"${foo}\";", "const tpl = `", "export class InTemplate {}", "`;",
            "export const enum Mode { A }", "export class Real extends Base<() => { x: number }>", "{", "  render() {",
            "    if (ok) /{/.test(s);", "    return (", "      <Wrapper", "        // Don't add extra props",
            "        title={`https://example.com/${id}`}", "      >",             "        visit http://example.com // visible text",
            '        { "}" }', "        {/* } */}", "        <_Foo>{a < b ? 1 : 2}</_Foo>", "        <Icon />",
            "      </Wrapper>", "    );", "  }", "  template() {",
            "    return `'${value.replace(/'/g, `'\\\\''`)}'`;", "  }", "  /* fake() {} */", "  after() {}", "}",
            "const tail = 1;", 'const cont = "foo{\\', 'bar";', "export class AfterCont {", "  method() {}", "}"]
        found = self.symbols("a.tsx", source)
        expected = {("const enum", "Mode"), ("class", "Real"), ("method", "render"), ("method", "template"),
            ("method", "after"), ("const", "tail"), ("class", "AfterCont"), ("method", "method")}
        self.assertTrue(expected <= found)
        self.assertFalse(any(name in {"Commented", "InTemplate", "fake"} for _, name in found))
        ts = ["export class Util {", "  run() {", "    const id = <T>(x: T) => x;", "    return id(1);",
            "  }", "  after() {}", "}"]
        self.assertTrue({("class", "Util"), ("method", "run"), ("method", "after")} <= self.symbols("b.ts", ts))
        tsx2 = ["export class C {", "  render() {", "    const el = <div title={`foo", "bar`}>{`baz",
            "qux`}</div>;", '    return <div prop={/}/.test(x) ? a > b : c}>{/}/.test(x) ? "yes" : "no"}</div>;',
            "  }", "  check() { const a = i++ / 2; const b = i-- / 2; }", "  foo<T extends Bar<Baz>>() {}",
            "  bar<T extends () => void>() {}", "  baz<T extends { a: string }>() {}", "  qux<T extends {",
            "    a: string", "  }>() {}", "  after() {}", "}", "const g1 = <T,>(x: T) => x;",
            "const g2 = <T extends unknown>(x: T) => x;", "export class AfterGeneric {", "  run() {}", "}"]
        found = self.symbols("c.tsx", tsx2)
        methods = {name for kind, name in found if kind == "method"}
        self.assertEqual(methods, {"render", "check", "foo", "bar", "baz", "qux", "after", "run"})
        self.assertTrue({("class", "AfterGeneric"), ("const", "g1"), ("const", "g2")} <= found)
        tsx3 = ['const el = <div prop={"foo\\', 'bar"} />;', "export class AfterEscaped {", "  runEscaped() {}",
            "}", "const f = <T extends {", "  a: string", "}>(x: T) => x;", "/*", "export class Fake {}", "*/",
            "export class AfterMultiline {", "  runMulti() {}", "}",
            "const bad = <T extends Foo", "a < b > c;", "/*", "export class Fake2 {}", "*/",
            "export class Recovered {", "  runRecovered() {}", "}"]
        found = self.symbols("d.tsx", tsx3)
        self.assertTrue({("const", "el"), ("class", "AfterEscaped"), ("method", "runEscaped"), ("const", "f"),
            ("class", "AfterMultiline"), ("method", "runMulti"), ("class", "Recovered"),
            ("method", "runRecovered")} <= found)
        self.assertNotIn(("class", "Fake"), found); self.assertNotIn(("class", "Fake2"), found)
        tsx4 = ["class GenericBody {", "  render() {", "    const f = <T extends {", '      note: ">"; // a > b',
            "      b: `{ > }`", "      /* } > */ c: string", "    }>(x: T) => x;", "  }", "  afterBody() {}", "}",
            "export class AfterGenericBody {", "  runBody() {}", "}"]
        found = self.symbols("e.tsx", tsx4)
        self.assertTrue({("class", "GenericBody"), ("method", "render"), ("method", "afterBody"),
            ("class", "AfterGenericBody"), ("method", "runBody")} <= found)
        ts5 = ["class GenericTs {", "  go() {", "    const f = <T extends {", '      note: ">"; // }',
            "      a: string", "    }>(x: T) => x;", "  }", "  afterTs() {}", "}"]
        found = self.symbols("f.ts", ts5)
        self.assertTrue({("class", "GenericTs"), ("method", "go"), ("method", "afterTs")} <= found)
        long_ts = ["class LongGeneric {", "  build() {", "    const f = <T extends {", "      a: string; // } >",
            "", '      b: "unbalanced', '      quote";', "      c: /* > { */ number;"]
        long_ts += ["      p%d: number" % k for k in range(15)] + ["    }>(x: T) => x;", "  }",
            "  afterLong() {}", "}", "export class AfterLongGeneric {", "  runLong() {}", "}"]
        found = self.symbols("g.ts", long_ts)
        self.assertTrue({("class", "LongGeneric"), ("method", "build"), ("method", "afterLong"),
            ("class", "AfterLongGeneric"), ("method", "runLong")} <= found)
        ts6 = ["const f = <T extends `a${", "  `b`", "  }c`>(x: T) => x;", "export class AfterTemplate {",
            "  runTmpl() {}", "}"]
        found = self.symbols("h.ts", ts6)
        self.assertTrue({("const", "f"), ("class", "AfterTemplate"), ("method", "runTmpl")} <= found)
        cap = ["class BraceCap {", "  work() {", "    const f = <T extends {"] + [""] * 21 + [
            "      p20: {", "  }", "  afterBrace() {}", "}", "export class AfterBraceCap {", "  runBrace() {}", "}"]
        found = self.symbols("i.ts", cap)
        self.assertTrue({("class", "BraceCap"), ("method", "afterBrace"), ("class", "AfterBraceCap"),
            ("method", "runBrace")} <= found)
    def test_callers_and_dollar_identifiers(self) -> None:
        self.write("a.rs", "fn make() -> Target {\n    target()\n}\nfn target() { target(); }\n")
        self.write("b.ts", "const $foo = 1;\nconst foo = 2;\n")
        self.write("r.rs", "fn r#match() {}\nfn call() {\n    match x { _ => {} }\n    r#match();\n}\n")
        with mock.patch.object(nav, "repo_root", return_value=self.root), mock.patch.object(
            nav, "tracked_files", return_value=["a.rs", "b.ts", "r.rs"]):
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                nav.cmd_callers(Namespace(name="target", limit=200, full=False))
                nav.cmd_callers(Namespace(name="Target", limit=200, full=False))
                nav.cmd_symbol(Namespace(name="match"))
                nav.cmd_callers(Namespace(name="r#match", limit=200, full=False))
            text = out.getvalue()
            self.assertIn("a.rs:2:", text); self.assertIn("a.rs:4:", text); self.assertIn("a.rs:1:", text)
            self.assertIn("r.rs:1: fn match", text); self.assertIn("r.rs:4:", text)
            self.assertNotIn("r.rs:3:", text)
            self.assertEqual(text.count("r.rs:1:"), 1)
            self.assertEqual([line for _, _, line in nav.search_word(self.root, "foo")], ["const foo = 2;"])
            self.assertEqual([line for _, _, line in nav.search_word(self.root, "$foo")], ["const $foo = 1;"])
    def test_outline_rejects_untracked_or_non_source_file(self) -> None:
        self.write("README.md", "# hi\n"); self.write("src/a.ts", "export class A {}\n"); self.write("scratch.rs", "fn main() {}\n")
        with mock.patch.object(nav, "repo_root", return_value=self.root), mock.patch.object(
            nav, "tracked_files", return_value=["src/a.ts"]):
            err = io.StringIO()
            with contextlib.redirect_stderr(err):
                self.assertEqual(nav.cmd_outline(Namespace(path="README.md", count=False)), 1)
                self.assertEqual(nav.cmd_outline(Namespace(path="scratch.rs", count=False)), 1)
            self.assertIn("no matching source files", err.getvalue())
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                self.assertEqual(nav.cmd_outline(Namespace(path="src/a.ts", count=False)), 0)
            self.assertIn("class A", out.getvalue())
    def test_output_sanitizes_control_characters(self) -> None:
        self.write("a.rs", "fn target() {}\nfn caller() { /*\x1b[31m*/ target(); }\n")
        with mock.patch.object(nav, "repo_root", return_value=self.root), mock.patch.object(
            nav, "tracked_files", return_value=["a.rs"]):
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                nav.cmd_callers(Namespace(name="target", limit=200, full=False))
            sanitized = out.getvalue()
            self.assertNotIn("\x1b", sanitized); self.assertIn("\\x1b[31m", sanitized)
            out = io.StringIO()
            with mock.patch.object(nav, "outline_file", return_value=[(1, "fn", "x")]), mock.patch.object(
                nav, "tracked_files", return_value=["bad\x1b.ts"]), contextlib.redirect_stdout(out):
                nav.cmd_outline(Namespace(path=".", count=False))
            sanitized = out.getvalue()
            self.assertNotIn("\x1b", sanitized); self.assertIn("bad\\x1b.ts", sanitized)
            for argv in (["nav.py", "outline", "src", "--\x1b[31m.ts"], ["nav.py", "symbol", "x", "--bogus\x1b[31m"]):
                out = io.StringIO()
                with contextlib.redirect_stderr(out), mock.patch.object(sys, "argv", argv), self.assertRaises(SystemExit):
                    nav.main()
                self.assertNotIn("\x1b", out.getvalue()); self.assertIn("\\x1b[31m", out.getvalue())

if __name__ == "__main__":
    unittest.main()
