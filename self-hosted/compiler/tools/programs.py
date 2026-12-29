#!/usr/bin/env python3
"""Write random programs of classes, enums and strings into a folder.

Each makes objects, gives them second names, puts them into each other, writes
to them directly and through functions, in branches and loops, and prints all it
has. `compare.py FOLDER` then runs them with both compilers: a missing copy or a
wrong count shows as another output, a crash or an object left behind.

No object with a name of its own is the value of a branch: the Rust compiler
does not copy it there (#3796).
"""

import argparse
import random
from pathlib import Path

TYPES = """use io::sync::print;

enum E { X(int), Y(A), Z, S(string), }
class A { pub n: int, pub s: string, }
class B { pub a: A, pub o: Option<A>, pub e: E, pub r: Result<A, string>, pub n: int, pub t: string, }
class D { pub b: B, pub c: B, pub k: int, }
impl A {
    pub fn show() -> string { return self.n.show() + self.s; }
    pub fn bump(int k) { self.n = (self.n + k) % 97; if k % 2 == 0 { self.s = self.s + "+"; } }
    pub fn put(string s) { self.s = s; }
    pub fn twin() -> A { return new A(self.n + 1, self.s); }
    pub fn me() -> A { return self; }
}
impl B {
    pub fn show() -> string {
        let o = match self.o { Option::Some(a) => a.show(), Option::None => "-" };
        let r = match self.r { Result::Ok(a) => a.show(), Result::Err(s) => s + "!" };
        return "<" + self.a.show() + "," + o + "," + of(self.e) + "," + r + "," + self.n.show() + self.t + ">";
    }
    pub fn take(A a) { self.a = a; self.n = self.n + 1; }
    pub fn maybe(Option<A> a) { self.o = a; }
    pub fn first() -> A { return self.a; }
    pub fn deep(int k) { self.a.bump(k); self.a.s = self.t; }
    pub fn swap(E e) -> E { let old = self.e; self.e = e; return old; }
}
fn of(E e) -> string { return match e { E::X(n) => n.show(), E::Y(a) => "y" + a.show(), E::Z => "z", E::S(s) => s }; }
fn touch(A a) { a.n = a.n + 10; }
fn both(A a, B b) { a.n = a.n + 1; b.a = a; a.n = a.n + 1; }
fn dig(D d, A a) { d.b.a.n = d.b.a.n + 3; d.c.a = a; d.b.t = a.s; }
fn pick(bool c, A a, A b) -> A { return if c { a } else { b }; }
fn pick_b(bool c, B a, B b) -> B { if c { return a; } return b; }
fn get(int n) -> Option<A> { if n % 3 == 0 { return None; } return Some(new A(n, "g")); }
fn chk(int n, A a) -> Result<A, string> { if n % 2 == 0 { return Err("e" + n.show()); } return Ok(a); }
fn mk(int n) -> B { return new B(new A(n, "a" + n.show()), None, E::Z, Err("r"), n, "t"); }
fn view(A a, B b) -> int { return a.n * 3 + b.a.n; }
"""
SPELLED = {"O": ": Option<A>"}


class Function:
    """The body of one function; `names` has the locals in scope by type."""

    def __init__(self, r):
        self.r = r
        self.names = {k: [] for k in "ABDEOS"}
        self.ints = ["x"]
        self.count = 0

    def fresh(self, kind):
        self.count += 1
        return f"{kind.lower()}{self.count}"

    def one(self, kind):
        return self.r.choice(self.names[kind])

    # Values. `deep` is how many more branches one may have in it.

    def int(self):
        some = [str(self.r.randint(0, 9)), self.r.choice(self.ints)]
        if self.names["A"]:
            some.append(self.one("A") + ".n")
        if self.names["B"]:
            some.append(self.one("B") + ".a.n")
        return self.r.choice(some)

    def test(self):
        return f"{self.int()} % {self.r.randint(2, 4)} == {self.r.randint(0, 1)}"

    def value_s(self, deep=2):
        some = ['"q"', '"w"']
        if self.names["A"]:
            some += [self.one("A") + ".s", self.one("A") + ".show()"]
        if self.names["B"]:
            some.append(self.one("B") + ".t")
        if self.names["S"]:
            some.append(self.one("S"))
        if deep:
            some.append(f"{self.value_s(0)} + {self.value_s(0)}")
        return self.r.choice(some)

    def place_a(self):
        some = self.names["A"] + [b + ".a" for b in self.names["B"]]
        some += [d + part for d in self.names["D"] for part in (".b.a", ".c.a")]
        return self.r.choice(some) if some else None

    def place_b(self):
        some = self.names["B"] + [d + part for d in self.names["D"] for part in (".b", ".c")]
        return self.r.choice(some) if some else None

    def made_a(self):
        """An `A` that a call or `new` gives."""
        p = self.place_a()
        return p + ".me()" if p and self.r.random() < 0.7 else f"new A({self.int()}, {self.value_s(1)})"

    def value_a(self, deep=2):
        some = [f"new A({self.int()}, {self.value_s(1)})"]
        if p := self.place_a():
            some += [p] * 4 + [p + ".me()", p + ".twin()"]
        if q := self.place_b():
            some.append(q + ".first()")
        if deep:
            some.append(f"pick({self.test()}, {self.value_a(0)}, {self.value_a(0)})")
            some.append(f"if {self.test()} {{ {self.made_a()} }} else {{ {self.made_a()} }}")
            some.append(f"get({self.int()}) ?? {self.made_a()}")
            if self.names["E"]:
                some.append(f"match {self.one('E')} {{ E::Y(z) => z.me(), default => {self.made_a()} }}")
            if self.names["O"]:
                some.append(f"match {self.one('O')} {{ Option::Some(z) => z.me(), Option::None => {self.made_a()} }}")
        return self.r.choice(some)

    def value_b(self, deep=2):
        parts = [self.value_a(0), self.value_o(), self.value_e(), self.value_r(), self.int(), self.value_s(1)]
        some = [f"mk({self.int()})", f"new B({', '.join(parts)})"]
        if q := self.place_b():
            some += [q] * 3
        if deep:
            some.append(f"pick_b({self.test()}, {self.value_b(0)}, {self.value_b(0)})")
        return self.r.choice(some)

    def value_d(self):
        some = [f"new D({self.value_b(0)}, {self.value_b(0)}, {self.int()})"] * 2
        if self.names["D"]:
            some.append(self.one("D"))
        return self.r.choice(some)

    def held(self, some, kind, field):
        """One of `some`, a local of that kind or that field of an object."""
        if self.names.get(kind):
            some.append(self.one(kind))
        if q := self.place_b():
            some.append(q + field)
        return self.r.choice(some)

    def value_o(self):
        return self.held(["Option::None", f"Option::Some({self.value_a(0)})", f"get({self.int()})"], "O", ".o")

    def value_e(self):
        return self.held(["E::Z", f"E::X({self.int()})", f"E::Y({self.value_a(0)})", f"E::S({self.value_s(1)})"], "E", ".e")

    def value_r(self):
        some = [f"Result::Ok({self.value_a(0)})", f"Result::Err({self.value_s(1)})", f"chk({self.int()}, {self.value_a(0)})"]
        return self.held(some, None, ".r")

    def value(self, kind):
        return getattr(self, "value_" + kind.lower())()

    # Statements, as lines.

    def block(self, deep, n):
        names = {k: list(v) for k, v in self.names.items()}
        lines = [line for _ in range(n) for line in self.statement(deep)]
        self.names = names
        return ["    " + line for line in lines]

    def write(self):
        some = []
        p, q = self.place_a(), self.place_b()
        if p:
            some += [f"{p}.n = {self.int()};", f"{p}.n += {self.int()} % 5;", f"{p}.s = {self.value_s()};"]
            some += [f"{p}.bump({self.int()});", f"{p}.put({self.value_s()});", f"touch({p});"]
        if q:
            some += [f"{q}.a = {self.value_a()};", f"{q}.o = {self.value_o()};", f"{q}.e = {self.value_e()};"]
            some += [f"{q}.r = {self.value_r()};", f"{q}.t = {self.value_s()};", f"{q}.take({self.value_a()});"]
            some += [f"{q}.maybe({self.value_o()});", f"{q}.deep({self.int()});", f"{q}.swap({self.value_e()});"]
            if self.names["A"]:
                some += [f"both({self.one('A')}, {q});", f"acc = acc + view({self.one('A')}, {q}).show();"]
        if self.names["D"]:
            d = self.one("D")
            some += [f"{d}.b = {self.value_b()};", f"{d}.c = {self.value_b()};", f"dig({d}, {self.value_a()});"]
        if not some:
            return []
        line = self.r.choice(some)
        if ".swap(" in line:
            old = self.fresh("e")
            self.names["E"].append(old)
            line = f"let {old} = {line}"
        return [line]

    def statement(self, deep):
        what = self.r.random()
        kind = self.r.choice("AABBDEOS")
        if what < 0.25:
            value, name = self.value(kind), self.fresh(kind)
            self.names[kind].append(name)
            return [f"let {name}{SPELLED.get(kind, '')} = {value};"]
        if what < 0.35 and self.names[kind]:
            return [f"{self.one(kind)} = {self.value(kind)};"]
        if what < 0.75:
            return self.write()
        if what < 0.85 and deep:
            head = f"if {self.test()} {{"
            return [head, *self.block(deep - 1, self.r.randint(1, 3)), "} else {", *self.block(deep - 1, self.r.randint(1, 2)), "}"]
        if what < 0.93 and deep:
            i = self.fresh("i")
            self.ints.append(i)
            body = self.block(deep - 1, self.r.randint(1, 4))
            self.ints.pop()
            leave = [f"    if {i} == 2 {{ {self.r.choice(['break;', 'continue;'])} }}"] if self.r.random() < 0.3 else []
            return [f"for {i} in 0..{self.r.randint(1, 4)} {{", *leave, *body, "}"]
        return self.show(self.one(kind), kind) if self.names[kind] else []

    def show(self, name, kind):
        if kind == "O":
            return [f"if let Option::Some(z) = {name} {{ acc = acc + z.show(); }}"]
        if kind == "D":
            return [f"acc = acc + {name}.b.show() + {name}.c.show();"]
        return [f"acc = acc + {dict(E=f'of({name})', S=name).get(kind, name + '.show()')};"]

    def text(self, name):
        lines = ['let acc = "";']
        for _ in range(self.r.randint(4, 14)):
            lines += self.statement(2)
        for kind, names in self.names.items():
            for n in names:
                lines += self.show(n, kind)
        return f"fn {name}(int x) -> string {{\n    " + "\n    ".join(lines) + "\n    return acc;\n}\n"


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("folder", type=Path)
    ap.add_argument("--from", dest="first", type=int, default=0, metavar="SEED", help="the first program's seed")
    ap.add_argument("--programs", type=int, default=20)
    ap.add_argument("--functions", type=int, default=25, help="how many a program has")
    args = ap.parse_args()
    args.folder.mkdir(parents=True, exist_ok=True)
    for seed in range(args.first, args.first + args.programs):
        r = random.Random(seed)
        functions = [Function(r).text(f"f{i}") for i in range(args.functions)]
        calls = [f'    let _ = print(f{i}({x}) + "\\n");' for i in range(args.functions) for x in (0, 5)]
        text = TYPES + "".join(functions) + "\nfn main() {\n" + "\n".join(calls) + "\n}\n"
        (args.folder / f"program_{seed}.coil").write_text(text)


if __name__ == "__main__":
    main()
