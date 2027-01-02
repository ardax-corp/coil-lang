#!/usr/bin/env python3
"""Compare the compiler in Coil with the one in Rust.

Compiles every .coil program under the given folders (`tests` and `examples`
by default) with both and, for the functions the one in Coil takes,

- compares the typed tree (`coil dissect --hir`),
- verifies the MIR,
- runs the program with that MIR in place of the Rust compiler's, and
  compares the output with that of the program as the Rust compiler made it,
  and what objects it leaves behind.

Needs `cargo build --release -p coil` and `cargo build --release -p compiler
--example mir_section`.
"""

import argparse
import collections
import concurrent.futures
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

PACKAGE = Path(__file__).resolve().parent.parent
REPO = PACKAGE.parent.parent
RELEASE = REPO / "target/release"
GRANTS = ["-A", "--allow-libc", "--allow-memory", "--allow-ffi-exec"]
# Programs whose output depends on a bug of the Rust compiler.
KNOWN = {
    "forall_lambda_capture.coil": "what a lambda holds, which the archive of the other says of its own: a whole program of ours runs",
    "variadic_cross_user.coil": "the numbers in the names of copies that other modules want",
    "open_record_structural.coil": "`()` in the text of an assertion, which the other writes as `unit`",
    "open_record_structural_shared.coil": "`()` in the text of an assertion, which the other writes as `unit`",
    "extern_typed_ptr.coil": "the order of the names in the text of a record type",
    "ffi_out.coil": "the order of the names in the text of a record type",
    "fs_tree_round_trip.coil": "the order of the names in the text of a record type",
    "process_spawn.coil": "the type of a field with an enum with values, which is its value",
    "named_spread_args_generic_fn.coil": "`f(...t)` where `f` writes to what `t` has: the other writes to the object that `t` shares with others",
    "annotated_let_generic_fn.coil": "a generic function that a local with a type holds",
    "variadic_across_modules.coil": "the numbers in the names of copies that other modules want",
    "record_variant_field_access.coil": "a field of one case of an enum: the other reads it from any case (#3856)",
    "record.coil": "a field of one case of an enum: the other reads it from any case (#3856)",
    "byte_wrap.coil": "`x **= f()` of bytes: the other runs the right side first",
    "phi_object_fields.coil": "what the test wants, which the other has right on main (#3796)",
    "static_method_value.coil": "the name of a generic function that a local holds",
    "reexport_qualified_paths.coil": "the name of a constant that another module gives on",
    "for_record_patterns.coil": "a record in a pattern, which the other takes apart field by field",
    "let_nested_record_patterns.coil": "a record in a pattern, which the other takes apart field by field",
    "thread_job_queue.coil": "whether a `match` at the end of a loop is its value",
    "tuple_ordering.coil": "a `readonly` tuple as it is written, where nothing writes to its items",
    "thread_shared.coil": "a string made of a `readonly` one is new, not `readonly`",
    "enum_unit_payload_shapes.coil": "a `()` in an enum has no word, and code of the other reads one",
    "task_panic_scope.coil": "what a lambda that only panics gives, `int` there", "task_scope.coil": "what a lambda that only panics gives, `int` there", "polyfn_local_escape.coil": "a generic function as a value of one type", "range_of_ord_type_param.coil": "a call of a local that is one generic function", "gen_state_machine.coil": "a generator there drops what it has when its function ends, not its block", "cow_callback_element_writes.coil": "what `.map()` of a `readonly` value makes is new, not `readonly`", "cow_open_callback_writes.coil": "what `.map()` of a `readonly` value makes is new, not `readonly`", "aliased_elements_equal.coil": "a match on a nested number is not the value of its block", "sroa_box_once_identity.coil": "an array given twice to a call that writes one (#3826)", "auto_par_static_nested.coil": "an array in a tuple that is assigned to a static", "auto_par_static_nested_alias.coil": "an array in a tuple that is assigned to a static", "for_mut_shared_generic.coil": "a class with a one-letter name, no type parameter", "prelude_enum_alias.coil": "the name of a case, not its alias", "instance_heads_imported_enums.coil": "the name of a case, not its alias"}
HEAD = re.compile(r"^\S.*$", re.M)


def quiet(cmd, **kw):
    try:
        return subprocess.run(cmd, stdin=subprocess.DEVNULL, capture_output=True, timeout=60, **kw)
    except subprocess.TimeoutExpired:
        return None


def no_numbers(text):
    """The text without which type parameter each is: the invariants of a generic
    class name it with types of their own there."""
    return re.sub(r"<T(, T)*>", "", re.sub(r"\b[Tt]\d+\b", "T", text))


def same_form(text):
    """The text without what only later passes read, or no pass does: whether a
    number is an `int` or a `byte` before it is one word (a `byte` may be written
    as a string), which numbers and indices were proved to be in range,
    an array literal that is assigned to a `Vec` is one, how a loop without a name calls it, which words an enum is,
    types left open in functions that never return, which case an enum's type was
    narrowed to, whether a statement ends, the module a case is written with, in
    what order the locals were numbered, how a class is spelled where one is made or its
    function called, whether the last statement of a `()`
    block is its value, and the `return Ok(())` at the end of a body."""
    text = without_end(text)
    text = re.sub(r"enum ([\w:]+) \{(?:[^{}]|\{[^{}]*\})*\}", r"\1", text)
    text = re.sub(r" \[(pair|niche)[ :\w]+\]", "", text)
    text = re.sub(r"::v\d+\b", "", text).replace(" result-mode", "")
    text = text.replace("lit () : unit", "make tuple : unit")
    text = re.sub(r"\A(.*\n  block) : \w+$", r"\1 : unit", text, flags=re.M)
    text = re.sub(r" : never$", " : unit", text, flags=re.M)
    text = re.sub(r"\b(?:\w+::)+(\w+::\w+#)", r"\1", text)
    text = re.sub(r"\bmake class [\w:]+ :", "make class :", text)
    text = re.sub(r"\bcall (?:\w+::)+(\w+ :)", r"call \1", text)
    text = stepped(text)
    order = {}
    text = re.sub(r"%(\d+)", lambda m: f"%{order.setdefault(m[1], len(order))}", text)
    text = re.sub(r" \{(?:nonneg|in-bounds)\}", "", text)
    text = re.sub(r'\blit "(.+)" : byte$', lambda m: f"lit {byte(m[1])}", text, flags=re.M)
    text = re.sub(r"\blit (\d+) : (int|byte)$", r"lit \1", text, flags=re.M)
    text = re.sub(r"\bassign : byte$", "assign : int", text, flags=re.M)
    text = re.sub(r"\bassign : \[(.+); \d+\]$", r"assign : Vec<\1>", text, flags=re.M)
    text = re.sub(r"\bfor (item|_)%", "for %", text)
    text = re.sub(r"\$lit\d+%", "$lit%", text)
    text = re.sub(r"\b__comptime_\d+", "__comptime_", text)
    text = unnamed(text)
    text = foralls(text)
    # The type parameters, which its first line names.
    named = dict.fromkeys(re.findall(r"\bt\d+\b", re.sub(r"\A(Function.*\)) -> t\d+$", r"\1", text.split("\n")[0])))
    for n, t in enumerate(named):
        text = re.sub(rf"\b{t}\b", f"T{n}", text)
    if text.startswith("Method") and len(named) > 1:
        # The one of a function of a trait has another number in its body.
        left = dict.fromkeys(re.findall(r"\bt\d+\b", text))
        if len(left) == 1:
            text = re.sub(r"\bt\d+\b", f"T{len(named) - 1}", text)
    if len(named) == 1 or not named and len(set(re.findall(r"[<(\s](t\d+)(?:[>,]| : | ->)", text))) == 1:
        # The one of the class, where the type of a field has parts.
        text = re.sub(r"(?<=[<(\s])t\d+(?=[>,]| : | ->)", "T0", text)
    if not named:
        # Those of the class, in the order they come.
        for n, t in enumerate(dict.fromkeys(re.findall(r"(?<=[<(\s])t\d+(?=[>,]| : | ->)", text))):
            text = re.sub(rf"(?<=[<(\s]){t}(?=[>,]| : | ->)", f"T{n}", text)
    text = re.sub(r"\A(.*) generic$", r"\1", text, flags=re.M)
    text = untailed(re.sub(r"( :| ->) t\d+$", r"\1 unit", text, flags=re.M).rstrip())
    text = foralls(text)
    # Those of the functions that go into a `forall` type.
    left = dict.fromkeys(re.findall(r"\bt\d+\b", text))
    text = re.sub(r"\bt\d+\b", lambda m: f"Q{list(left).index(m[0])}", text)
    if ": macro::Code\n" in text:
        # Rust splits the text of a template at its braces and strings.
        text = re.sub(r"^ *bin StrConcat : string\n", "", text, flags=re.M).replace("__coil_join", "join")
        text = re.sub(r"^ +", "", text, flags=re.M)
        text = re.sub(r'" : string\nlit "', "", text)
        text = re.sub(r'^lit "" : string\n', "", text, flags=re.M)
    return re.sub(r"\n    return : unit\n      make Result::Ok#0 : Result<unit, \w+>\n        make tuple : unit\Z", "", text)


def foralls(text):
    """The type parameters of a `forall` in the order they come in the type, and all by
    their place in the text."""

    def ordered(m):
        rest = text[m.end() :].split("\n")[0]
        said = {x.split(":")[0]: x for x in m[1].split(", ")}
        order = [t for t in dict.fromkeys(re.findall(r"\bt\d+\b", rest)) if t in said]
        return "forall " + ", ".join(said[t] for t in order) + ". "

    if "forall " not in text:
        return text
    text = re.sub(r"\bforall (t\d+[^.\n]*)\. ", ordered, text)
    lines = text.split("\n")
    for i, line in enumerate(lines):
        own = dict.fromkeys(t for m in re.finditer(r"\bforall (t\d+[^.\n]*)\. ", line) for t in re.findall(r"\bt\d+\b", m[1]))
        for n, t in enumerate(own):
            line = re.sub(rf"\b{t}\b", f"R{n}", line)
        lines[i] = line
    return "\n".join(lines)


def without_end(text):
    """A generator there has a `return` after a body that never ends."""
    out = []
    for part in re.split(r"(?m)^(?=Function )", text):
        lines = part.rstrip("\n").split("\n")
        end = ["    return : never", "      make GeneratorStep::Returned#1", "        make tuple : unit"]
        if (
            lines[0].endswith(" coro")
            and lines[1:3] == ["  block : never", "    block : never"]
            and len(lines) > 6
            and all(a.startswith(b) for a, b in zip(lines[-3:], end))
        ):
            part = "\n".join([lines[0]] + [l[2:] for l in lines[2:-3]]) + "\n"
        out.append(part)
    return "".join(out)


def stepped(text):
    """The text of a generator, or of what runs one, without the type an endless
    one returns, which nothing tells, what the last `yield` of a block leaves, and
    whether `expect_yield` is called or the `match` it is."""
    if not text.split("\n")[0].endswith(" generic"):
        one = r"[^<>,()]+(?:<[^<>]*>)?|\([^()]*\)"
        text = re.sub(rf"(coroutine<(?:{one}))(, (?:{one})), [tT]\d+>", lambda m: m[1] + ("" if m[2] == ", unit" else m[2]) + ">", text)
    if " coro" in text.split("\n")[0]:
        text = re.sub(r"^( *(?:block|if|match)) : Option<unit>$", r"\1 : unit", text, flags=re.M)
    for case, name, why in ("Yielded#0", "yield", "expected a yield, generator finished"), ("Returned#1", "return", "expected completion, generator yielded"):
        text = re.sub(rf"""^( *)match( : .*\n(?:\1  .*\n)+?)\1  GeneratorStep::{case}\(payload%\d+\) =>
\1    local payload%\d+ : .*
\1  _ =>
\1    builtin Panic .*
\1      lit "{why}" : string$""", rf"\1call .expect_{name}\2", text, flags=re.M)
    return re.sub(r"\n+(?=\n)", "", text)


def byte(literal):
    """The number of a string literal of one byte, as the tree prints it."""
    raw = re.sub(r"\\(.)", r"\1", literal)
    if raw.startswith("\\x"):
        return int(raw[2:], 16)
    if raw.startswith("\\u"):
        return int(raw[3:-1], 16)
    return {"\\n": 10, "\\r": 13, "\\t": 9, "\\0": 0, "\\e": 27}.get(raw, ord(raw[-1]))


def defines(file):
    """What the `// @flags` line of a test gives compile-time code."""
    line = re.search(r"^// @flags (.*)$", file.read_text(errors="replace"), re.M)
    words = line[1].split() if line else []
    return [x for a, b in zip(words, words[1:]) if a == "--define" or a.startswith("--comptime-") for x in (a, b)]


def unnamed(text):
    """The text with `named x` left out over the value it names, and a value that
    was bound to `arg0` first, to keep the order of the arguments, in its place;
    also without the steps from an enum with numbers to its number."""
    if "named " not in text and "builtin Retype" not in text:
        return text
    rows = [(len(x) - len(x.lstrip()), x.lstrip()) for x in text.split("\n")]

    def tree(at, pad):
        nodes = []
        while at < len(rows) and rows[at][0] >= pad:
            below, after = tree(at + 1, rows[at][0] + 1)
            nodes.append((rows[at][1], below))
            at = after
        return nodes, at

    def plain(nodes, bound):
        out = []
        for head, below in nodes:
            if head.startswith(("named ", "builtin Retype ")):
                out += plain(below, bound)
            elif (m := re.match(r"local (arg\d+%\d+)", head)) and m[1] in bound:
                out += bound[m[1]]
            elif head.startswith("block") and below and re.match(r"let arg\d+%", below[0][0]):
                inner = dict(bound)
                for h, b in below:
                    if m := re.match(r"let (arg\d+%\d+)", h):
                        inner[m[1]] = plain(b, inner)
                    else:
                        out += plain(b, inner)
            else:
                out.append((head, plain(below, bound)))
        return out

    def flat(nodes, pad):
        return [y for head, below in nodes for y in [" " * pad + head, *flat(below, pad + 2)]]

    return "\n".join(flat(plain(tree(0, 0)[0], {}), 0))


def untailed(text):
    """The text with the tail of each `()` block as one more statement."""
    out, blocks, moved = [], [], []
    for line in text.split("\n"):
        body = line.lstrip()
        pad = len(line) - len(body)
        while blocks and blocks[-1][0] >= pad:
            blocks.pop()
        while moved and moved[-1] >= pad:
            moved.pop()
        if body == "=>" and blocks and blocks[-1] == (pad - 2, True):
            moved.append(pad)
            continue
        blocks.append((pad, body == "block : unit"))
        out.append(" " * (pad - 2 * len(moved)) + body)
    return "\n".join(out)


def ranked(text):
    """The text with the lambdas of each function numbered in the order it makes
    them: the number is a place, another one for what a macro was given."""
    order = {}
    for m in re.finditer(r"(?m)^ +lambda (.*)::<lambda@(\d+)> : ", text):
        inner = order.setdefault(m[1], {})
        inner.setdefault(m[2], len(inner))

    def name(m):
        of, out = m[1], m[1]
        for n in re.findall(r"@(\d+)", m[2]):
            out += f"::<lambda@{order.get(of, {}).get(n, n)}>"
            of += f"::<lambda@{n}>"
        return m[0].replace(m[1] + m[2], out)

    return re.sub(r"(?m)^(?: +lambda |Lambda )(.*?)((?:::<lambda@\d+>)+)(?= : |\()", name, text)


def untold(want, got):
    """Whether they differ only in types that nothing tells, `int` or `()` in Coil, or
    in the `readonly` parameters of a trait's own method, which Rust does not say."""
    if got.startswith("Method ") and "readonly " in got:
        head, _, rest = got.partition("\n")
        got = head.replace("readonly ", "") + "\n" + rest
    form = re.sub(r"\bT\d+\b", r"(?:T\\d+|int|unit)", re.escape(want))
    return "(?:T" in form and re.fullmatch(form, got) is not None


def by_name(text, others):
    """The text with each other name of a generic function, `let f = id;`, as
    what it names: the type of the name is open there. `others` are those of
    each function, for the lambdas that hold them."""
    head = text.split("\n", 1)[0]
    mine = {}
    if m := re.match(r"Lambda (.*)::<lambda@\d+>\(", head):
        held = re.search(r"(?m)^  captures (.*)$", text)
        names = [x.strip() for x in held[1].split(",")] if held else []
        for x in names:
            if x.split("%")[0] in others.get(m[1], {}):
                mine[x] = others[m[1]][x.split("%")[0]]
        left = ", ".join(x for x in names if x not in mine)
        if mine:
            text = text.replace(held[0] + "\n", f"  captures {left}\n" if left else "", 1)
    left, done = mine, dict(mine)
    while True:
        for x, of in left.items():
            text = re.sub(rf"\bcall value : (.*)\n +local {re.escape(x)} : .*", rf"call {of[7:]} : \1", text)
            text = re.sub(rf"\blocal {re.escape(x)} :", f"{of} :", text)
        left = {}
        # Another name of another name comes next.
        for m in re.finditer(r"^ +let (\w+%\d+): (.*) : unit\n +(global [\w:]+) : .*\n", text, re.M):
            if m[1][0] == "_":
                # The result of one that never returns is open.
                text = text.replace(m[0], re.sub(r"-> t\d+ :", "-> unit :", m[0]), 1)
            elif re.search(r"\bt\d+\b", m[2]) and " -> " in m[2]:
                text = text.replace(m[0], "", 1)
                left[m[1]] = done[m[1]] = m[3]
        if not left:
            break
    mine = done
    if m := re.match(r"(?:Function|Method|Lambda|Test) (.*?)\(", head):
        others[m[1]] = {x.split("%")[0]: of for x, of in mine.items()}
    return text


def functions(text):
    """The HIR of each function, by name."""
    text = ranked(text)
    out, starts, others = {}, list(HEAD.finditer(text)), {}
    parts = [text[m.start():end] for m, end in zip(starts, [m.start() for m in starts[1:]] + [len(text)])]
    # A lambda comes after what makes it here.
    for x in sorted(parts, key=lambda x: x.split("\n", 1)[0].count("::<lambda@")):
        if name := re.match(r"(?:Function|Method|Lambda) (.*?)\(|Test (test .*)\(\)", x):
            name, n = name[1] or name[2], 2
            if name in out and "::<lambda@" not in name:
                # Functions of one name.
                while f"{name} #{n}" in out:
                    n += 1
                name = f"{name} #{n}"
            # `let v: Vec<byte> = "ab"` is a `[byte; 2]` in Rust.
            x = re.sub(r"^( +let \w+%\d+): (?:Vec<byte>|\[byte; \d+\]) : unit\n(?= +make array : \[byte; \d+\]\n)", r"\1: bytes : unit\n", x, flags=re.M)
            # `v[i] += 0.5` of a `float32` is a `float` in Rust; nothing reads it.
            x = x.replace(" assign : float32\n", " assign : float\n")
            out.setdefault(name, same_form(by_name(x, others)))
    return out


def differ(want, got):
    for n, (a, b) in enumerate(zip(want.split("\n"), got.split("\n")), 1):
        if a != b:
            return f"line {n}\n  Rust: {a[:200]}\n  Coil: {b[:200]}"
    return "one ends before the other"


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("folders", nargs="*", type=Path, default=[REPO / "tests", REPO / "examples"])
    ap.add_argument("--stdlib", type=Path, default=REPO.parent / "coil-stdlib/src")
    ap.add_argument("--every", type=int, default=1, metavar="N", help="take one file of N")
    ap.add_argument("--show", type=int, default=10, metavar="N", help="print N cases of each kind")
    ap.add_argument("--why", action="store_true", help="count what the functions not taken need")
    ap.add_argument("--no-run", action="store_true", help="compare the typed trees only")
    args = ap.parse_args()
    files = sorted(
        f for d in args.folders for f in ([d.resolve()] if d.is_file() else d.resolve().rglob("*.coil"))
        if "compile_fail" not in f.parts
    )[::args.every]
    stdlib = args.stdlib.resolve()

    def roots(f):
        return ["--root", stdlib, "--root", REPO / "examples/src", "--root", f.parent]

    counts = collections.Counter()

    def report(kind, f, why):
        counts[kind] += 1
        if counts[kind] <= args.show:
            print(f"{kind}: {f}: {why}")

    pool = concurrent.futures.ThreadPoolExecutor(os.cpu_count())
    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)
        (tmp / "rust").mkdir()
        (tmp / "coil").mkdir()

        # Both runs below are of the compiler as it is now.
        if subprocess.run([RELEASE / "coil", "compile", "-A", "--root", "src", "--root", "../syntax/src", "--root", "../mir/src", "--root", stdlib,
                           "tools/compile.coil", "-o", tmp / "compile.ccoil"], cwd=PACKAGE).returncode:
            sys.exit("no compiler")

        def compile_all(rust):
            listing = tmp / "list"
            listing.write_text("".join(f"{f}\n" for f in files))
            done = subprocess.run([RELEASE / "coil", "run", "-A", tmp / "compile.ccoil", "--", "--root", stdlib, "--root", REPO / "examples/src", "--prelude", REPO / "compiler/src/prelude", *GRANTS, "--file-flags", tmp / "coil", rust, listing], cwd=REPO)
            if done.returncode:
                last = tmp / "coil/last"
                sys.exit(f"stopped at {last.read_text()}" if last.exists() else "not started")

        # The Rust compiler is the slow one: give it only the files where
        # there is something to compare.
        total, needs = len(files), collections.Counter()
        compile_all(tmp / "none")
        for i in range(total):
            for line in filter(None, (tmp / f"coil/{i}.no").read_text().split("\n")):
                needs[re.sub(r"`[^`]*`", "`…`", line.split(": ", 1)[1])] += 1
        files = [f for i, f in enumerate(files) if (tmp / f"coil/{i}.hir").stat().st_size or "Error:" in (tmp / f"coil/{i}.err").read_text()]

        def build(job):
            i, f = job
            done = quiet([RELEASE / "coil", "compile", "-O", "0", "--no-build-cache", "--include-tests", *GRANTS, *defines(f), *roots(f), f, "-o", tmp / f"{i}.ccoil"], cwd=REPO)
            return i if done and done.returncode == 0 else None

        built = [i for i in pool.map(build, enumerate(files)) if i is not None]
        subprocess.run([RELEASE / "examples/mir_section", "read", tmp / "rust"], input="".join(f"{tmp}/{i}.ccoil\n" for i in built), text=True, check=True)
        # `read` numbers its files by their place in the list.
        for kind in ("cnmir", "strings"):
            for n, i in enumerate(built):
                (tmp / f"rust/{n}.{kind}").rename(tmp / f"rust/{i}.{kind}_")
            for i in built:
                (tmp / f"rust/{i}.{kind}_").rename(tmp / f"rust/{i}.{kind}")
        compile_all(tmp / "rust")

        def check(i):
            f, out = files[i], []
            got = functions((tmp / f"coil/{i}.hir").read_text())
            if err := (tmp / f"coil/{i}.err").read_text():
                if "Error:" in err:
                    out.append(("an error in a good program", err))
            if not got:
                return i, out
            dis = quiet([RELEASE / "coil", "dissect", "-O", "0", "--hir", "--tests", "--no-build-cache", *GRANTS, *defines(f), *roots(f), f], cwd=REPO)
            # The type of a `... xs` that is given nothing has another spelling there.
            want = functions(re.sub(r": \(\)(?=[,)\n])", ": unit", dis.stdout.decode(errors="replace")))
            for name, text in got.items():
                # Of functions of one name the one with these parameters.
                head = text.split("\n", 1)[0]
                base = name.split(" #")[0]
                name = next((x for x, y in want.items() if x.split(" #")[0] == base and y.split("\n", 1)[0] == head), name)
                if name not in want:
                    out.append(("HIR of an unused function", None))
                elif want[name] == re.sub(r" overload#\d+", lambda m: m[0] if m[0] in want[name] else "", text) or untold(want[name], text) or "contract violated" in text and no_numbers(want[name]) == no_numbers(text):
                    out.append(("same HIR", None))
                elif f.name in KNOWN:
                    out.append(("other HIR for a known reason", KNOWN[f.name]))
                else:
                    out.append(("other HIR", f"{name}: {differ(want[name], text)}"))
            section = tmp / f"coil/{i}.cnmir"
            if args.no_run or not section.exists():
                return i, out
            for line in filter(None, (tmp / f"coil/{i}.bad").read_text().split("\n")):
                out.append(("refused MIR", line))
            names = list(filter(None, (tmp / f"coil/{i}.in").read_text().split("\n")))
            if not names:
                return i, out
            new = tmp / f"{i}.new.ccoil"
            packed = subprocess.run([RELEASE / "examples/mir_section", "pack", tmp / f"{i}.ccoil", section, new, tmp / f"coil/{i}.strings", tmp / f"coil/{i}.types"], capture_output=True, text=True)
            if packed.returncode:
                return i, out + [("not packed", packed.stderr)]
            leaks = dict(os.environ, COIL_RC_LEAKS="1")
            a, b, again = (quiet([RELEASE / "coil", "run", *GRANTS, x], cwd=f.parent, env=leaks) for x in (tmp / f"{i}.ccoil", new, tmp / f"{i}.ccoil"))
            if a and b and again and "fn drop(" in f.read_text(errors="replace"):
                # The order in which objects go at one place is not specified, and
                # Rust's -O 0 keeps those of a block until its function returns.
                for r in a, b, again:
                    r.stdout = b"\n".join(sorted(r.stdout.split(b"\n")))
            if a is None or again is None or (a.stdout, a.returncode) != (again.stdout, again.returncode):
                out.append(("run differs each time", None))
            elif b is not None and (a.stdout, a.returncode) != (b.stdout, b.returncode) and f.name in KNOWN:
                out.append(("other run for a known reason", KNOWN[f.name]))
            elif b is None or (a.stdout, a.returncode) != (b.stdout, b.returncode):
                out.append(("other run", f"{', '.join(names)}\n" + ("no end" if b is None else (b.stdout + b.stderr).decode(errors="replace")[:600])))
            elif b"rc-leaks" in b.stderr and b"rc-leaks" not in a.stderr:
                out.append(("leaks", f"{', '.join(names)}\n{b.stderr.decode(errors='replace')[-300:]}"))
            else:
                out.append(("same run", None))
                out += [("function run", None)] * len(names)
            return i, out

        for i, results in pool.map(check, built):
            for kind, why in results:
                if why is None:
                    counts[kind] += 1
                else:
                    report(kind, files[i], why)
        print(f"{total} files, {len(built)} compared:", ", ".join(f"{n} {v}" for v, n in counts.most_common()))
        print(f"{sum(needs.values())} functions not taken yet")
        if args.why:
            for why, n in needs.most_common(40):
                print(f"{n:6} {why}")
    good = {"same HIR", "HIR of an unused function", "same run", "function run", "run differs each time"}
    sys.exit(not set(counts) <= good)


if __name__ == "__main__":
    main()
