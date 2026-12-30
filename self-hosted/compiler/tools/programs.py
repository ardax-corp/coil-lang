#!/usr/bin/env python3
"""Write random programs of classes, enums, tuples, strings, Vecs, maps and generics into a folder.

Each makes objects, gives them second names, puts them into each other, writes
to them directly and through functions, in branches and loops, and prints all it
has. `compare.py FOLDER` then runs them with both compilers: a missing copy or a
wrong count shows as another output, a crash or an object left behind. Some
functions panic at an index; each runs as a task, so the program goes on and
what the function had must be let go. With `--plain` there are no tasks: the first
panic ends the program.

No object with a name of its own is the value of a branch: the Rust compiler
does not copy it there (#3796), and no function that writes a parameter gets the
result of another one (#3800). No item of a tuple is given to one that writes to
a copy of its parameter (#3808).
"""

import argparse
import random
from pathlib import Path

TYPES = """use collections::map::HashMap;
use io::sync::print;
use task::{scope, Scope, TaskError};
use string::{format, from_bytes, slice_bytes, to_bytes, StringError};

#[derive(Eq, Hash)]
class Q { pub n: int, pub s: string, pub o: Option<int>, }
#[derive(Show, Eq, Ord, Hash)]
enum C { Low, At(int, string), Of(Q), Two { a: int, b: string }, }
#[derive(Eq)]
class G<T> { pub x: T, pub all: Vec<T>, pub c: C, }
#[derive(Show, Eq, Ord, Default)]
class J { pub n: int, pub s: string, }
trait Sized<T> { fn size(T t) -> int; fn more(T t, int k) -> int { return t.size() * 2 + k; } }
impl Lt for Q { pub fn lt(Q t, Q o) -> bool { return t.n < o.n; } }
impl Le for Q { pub fn le(Q t, Q o) -> bool { return t.n <= o.n; } }
impl Gt for Q { pub fn gt(Q t, Q o) -> bool { return t.n > o.n; } }
impl Ge for Q { pub fn ge(Q t, Q o) -> bool { return t.s >= o.s; } }
impl Ord for Q {}
impl Default for Q { pub static fn default() -> Q { return new Q(7, "d", None); } }
impl Q { pub fn me() -> Q { return self; } }
impl Show for Q { pub fn show(Q t) -> string { return "q" + t.n.show() + t.s; } }
impl Sized for Q { pub fn size(Q t) -> int { return t.n + t.s.len(); } }
impl Sized for C { pub fn size(C t) -> int { return match t { C::Of(q) => q.more(1), C::At(n, s) => n + s.len(), default => 3 }; } pub fn more(C t, int k) -> int { return k; } }
impl Sized for string { pub fn size(string t) -> int { return t.len(); } }
impl Add for Q { pub fn add(Q t, Q o) -> Q { return new Q(t.n + o.n, t.s + o.s, o.o); } }
fn total<T: Sized>(Vec<T> v) -> int { let n = 0; for x in v { n += x.more(n % 7); } return n; }
fn most<T: Ord>(T a, T b) -> T { if a < b { return b; } return a; }
fn alike<T: Eq>(Vec<T> v, T x) -> int { let n = 0; for y in v { if x == y { n += 1; } } return n; }
fn told<T: Show>(T a, Option<T> b) -> string { return a.show() + b.show(); }
enum E { X(int), Y(A), Z, S(string), }
enum F { M(A, int), N(string, E, A), V { a: A, s: string, v: Vec<A> }, K(E), U, R(F, F), O(Option<A>), T((A, int, string), int), }
enum P { I(int), S(string), B(P, P), W(string, int), N, }
class A { pub n: int, pub s: string, }
class B { pub a: A, pub o: Option<A>, pub e: E, pub r: Result<A, string>, pub n: int, pub t: string, pub v: Vec<A>, pub w: Vec<E>, pub f: F, pub g: (A, int, string), pub h: ((A, string), E, int), }
class D { pub b: B, pub c: B, pub k: int, }
class Calls { pub f: int -> A, pub all: Vec<int -> A>, pub a: A, }
fn kept(Calls o, A q) -> A { o.a = q; q.n += 1; return q; }
fn kept_too(Calls o, A q) -> A { q.n += 2; let c = q; o.a = c; return c; }
fn kept_in(Calls o, A q) -> A { let c = o.a; o.a = q; return c; }
class Log { pub t: string, }
fn pinned(fn(Calls, A) -> A f, Calls o, A q, Log log) { let z = f(o, q); q.n += 1; z.n += 5; let y = f(o, q); q.n += 3; o.a.n += 7; log.t = z.show() + y.show() + q.show() + o.a.show(); }
fn ident<T>(T x) -> T { return x; }
fn joined<T: Show>(T x, T y) -> string { return x.show() + y.show(); }
fn two<T>(T x) -> (T, T) { return (x, x); }
fn w0(string s) -> Option<int> { if s.len() > 1 { return Some(s.len()); } return None; }
fn lone(string s) -> Result<int, string> { if s.len() > 1 { return Err(s + "?"); } return Ok(s.len()); }
fn touched(A q) -> A { q.n += 10; return q; }
fn same_a(A q) -> A { return q; }
fn passed(A -> A f, A q) -> A { return f(q); }
fn chain(A -> A f, A -> A g) -> (A -> A) { return fn (A q) use (f, g) => g(f(q)); }
fn shown_o(int -> Option<int> f, int x) -> string { return match f(x) { Some(q) => q.show(), None => "-" } + (f(x + 3) ?? 1).show(); }
fn shown_r(string -> Result<int, string> f, string s) -> string { return match f(s) { Ok(q) => q.show(), Err(e) => e }; }
fn pair_e(E -> (A, int, string) f, E e) -> (A, int, string) { return f(e); }
fn to_e(fn(A, int) -> E f, A q, int k) -> E { return f(q, k); }
class Box<T> { pub item: T, pub old: Option<T>, pub all: Vec<T>, pub n: int, }
enum Tree<T> { Leaf, One(T), Node(Tree<T>, T, Tree<T>), }
impl Box<T> {
    pub static fn of(T x) -> Box<T> { return new Box(x, None, [x], 1); }
    pub fn put(T x) -> T { let was = self.item; self.old = Some(was); self.item = x; self.all.push(was); self.n += 1; return was; }
    pub fn get() -> T { return self.item; }
    pub fn both<U>(U y) -> Box<(T, U)> { return new Box((self.item, y), None, Vec::new(), self.n); }
    pub fn turn() { if self.all.len() > 1 { let x = self.all[0]; self.all[0] = self.item; self.item = x; } }
}
class Walk<T> { pub v: Vec<T>, pub at: int, }
class Bag<T> { pub v: Vec<T>, }
class Steps { pub a: A, pub left: int, }
impl Iterator for Walk<T> { type Item = T; pub fn next(Walk<T> w) -> Option<T> { if w.at >= w.v.len() { return None; } w.at += 1; return Some(w.v[w.at - 1]); } }
impl IntoIterator for Bag<T> { type Item = T; type IntoIter = Walk<T>; pub fn into_iter(Bag<T> b) -> Walk<T> { return new Walk(b.v, 0); } }
impl Iterator for Steps { type Item = A; pub fn next(Steps s) -> Option<A> { if s.left <= 0 { return None; } s.left -= 1; s.a.bump(s.left); return Some(s.a); } }
fn gather<I: Iterator>(I it) -> Vec<I::Item> { let out: Vec<I::Item> = Vec::new(); for x in it { out.push(x); } return out; }
fn first_of<I: Iterator>(I it, I::Item or) -> I::Item { for x in it { return x; } return or; }
fn id<T>(T x) -> T { return x; }
fn flip<T, U>(T a, U b) -> (U, T) { return (b, a); }
fn fill<T>(Vec<T> v, T x, int n) { while v.len() < n { v.push(x); } }
fn at<T>(Vec<T> v, int i, T or) -> T { if i >= v.len() { return or; } return v[i]; }
fn grow<T>(Tree<T> t, T x) -> Tree<T> { return match t { Tree::Leaf => Tree::One(x), Tree::One(y) => Tree::Node(Tree::Leaf, y, Tree::One(x)), Tree::Node(a, y, b) => Tree::Node(grow(b, x), y, a) }; }
fn top<T>(Tree<T> t, T or) -> T { return match t { Tree::Leaf => or, Tree::One(x) => x, Tree::Node(Tree::One(x), _, _) => x, Tree::Node(_, x, _) => x }; }
fn items<T>(Tree<T> t, Vec<T> into) { match t { Tree::Leaf => (), Tree::One(x) => into.push(x), Tree::Node(a, x, b) => { items(a, into); into.push(x); items(b, into); }, } }
fn box_a(Box<A> b) -> string { return "b" + b.item.show() + all_a(b.all) + b.n.show() + match b.old { Some(a) => a.show(), None => "" }; }
fn box_s(Box<string> b) -> string { return "b" + b.item + all_s(b.all) + b.n.show() + (b.old ?? ""); }
fn tree_a(Tree<A> t) -> string { let v: Vec<A> = []; items(t, v); return "t" + all_a(v); }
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
        return "<" + self.a.show() + "," + o + "," + of(self.e) + "," + r + "," + self.n.show() + self.t + all_a(self.v) + all_e(self.w) + off(self.f) + of_g(self.g) + of_h(self.h) + ">";
    }
    pub fn take(A a) { self.a = a; self.n = self.n + 1; }
    pub fn maybe(Option<A> a) { self.o = a; }
    pub fn first() -> A { return self.a; }
    pub fn deep(int k) { self.a.bump(k); self.a.s = self.t; }
    pub fn add(A a) { self.v.push(a); self.w.push(E::Y(a)); self.v[0].n += 2; }
    pub fn swap(E e) -> E { let old = self.e; self.e = e; return old; }
}
fn of(E e) -> string { return match e { E::X(n) => n.show(), E::Y(a) => "y" + a.show(), E::Z => "z", E::S(s) => s }; }
fn off(F f) -> string {
    return match f {
        F::M(a, n) => "m" + a.show() + n.show(),
        F::N(s, E::Y(a), b) => "ny" + s + a.show() + b.show(),
        F::N(s, e, b) => "n" + s + of(e) + b.show(),
        F::V { s, a, v } => "v" + a.show() + s + all_a(v),
        F::K(E::X(n)) => "kx" + n.show(),
        F::K(e) => "k" + of(e),
        F::R(F::M(a, 1), g) => "r1" + a.show() + off(g),
        F::R(f, g) => "r" + off(f) + "/" + off(g),
        F::O(Some(a)) => "o" + a.show(),
        F::O(None) => "o-",
        F::T(g, m) => "t" + of_g(g) + m.show(),
        F::U => "u",
    };
}
fn turned(F f) -> F {
    return match f {
        F::M(a, n) => { a.n += n; F::N("t", E::Y(a), a) },
        F::N(s, e, b) => { let c = b; c.s = s; F::V { a: b, s: s, v: [c] } },
        F::V { a, s: _, v } => { v.push(a); F::R(F::M(a, v.len()), F::V { v: v, a: v[0], s: "z" }) },
        F::R(g, h) => if off(g).len() > 60 { h } else { F::R(turned(h), g) },
        F::K(e) => F::N("k", e, new A(4, "k")),
        F::T(g, n) => { let (a, m, s) = g; a.n += m; F::T((a, n, s + "f"), g[0].n) },
        default => f,
    };
}
fn in_f(F f, A or) -> A { return match f { F::M(a, _) => a, F::N(_, _, a) => a, F::V { a, v: _, s: _ } => a, F::T(g, _) => g[0], F::R(g, _) => in_f(g, or), default => or }; }
fn text(P p) -> string { return match p { P::I(n) => n.show(), P::S(s) => s, P::B(a, b) => "(" + text(a) + text(b) + ")", P::W(s, n) => s + n.show(), P::N => "n" }; }
fn both_p(P p) -> P { return match p { P::B(a, P::N) => a, P::B(P::S(s), b) => P::B(b, P::W(s, 1)), P::W(s, n) => P::B(P::S(s), P::I(n)), default => P::B(p, p) }; }
fn touch(A a) { a.n = a.n + 10; }
fn both(A a, B b) { a.n = a.n + 1; b.a = a; a.n = a.n + 1; }
fn dig(D d, A a) { d.b.a.n = d.b.a.n + 3; d.c.a = a; d.b.t = a.s; }
fn pick(bool c, A a, A b) -> A { return if c { a } else { b }; }
fn pick_b(bool c, B a, B b) -> B { if c { return a; } return b; }
fn get(int n) -> Option<A> { if n % 3 == 0 { return None; } return Some(new A(n, "g")); }
fn chk(int n, A a) -> Result<A, string> { if n % 2 == 0 { return Err("e" + n.show()); } return Ok(a); }
fn mk(int n) -> B { return new B(new A(n, "a" + n.show()), None, E::Z, Err("r"), n, "t", [new A(1, "v")], [], F::U, (new A(n, "g"), n, "h"), ((new A(2, "i"), "j"), E::X(n), 3)); }
fn all_a(Vec<A> v) -> string { let t = "["; for a in v { t = t + a.show() + " "; } return t + "]"; }
fn all_e(Vec<E> v) -> string { let t = "{"; for e in v { t = t + of(e) + " "; } return t + "}"; }
fn all_s(Vec<string> v) -> string { let t = "("; for s in v { t = t + s + " "; } return t + ")"; }
fn all_g(Vec<(A, int, string)> v) -> string { let t = "|"; for (a, n, s) in v { t = t + a.show() + n.show() + s + " "; } return t + "|"; }
fn all_h(Vec<((A, string), E, int)> v) -> string { let t = "/"; for h in v { t = t + of_h(h) + " "; } return t + "/"; }
fn of_g((A, int, string) g) -> string { return "g" + g[0].show() + g[1].show() + g[2]; }
fn of_h(((A, string), E, int) h) -> string { let ((a, s), e, n) = h; return "h" + a.show() + s + of(e) + n.show(); }
fn next_g((A, int, string) g) -> (A, int, string) { let (a, n, s) = g; a.n += n; return (a, (n + 1) % 50, g[0].s); }
fn next_h(((A, string), E, int) h, A a) -> ((A, string), E, int) { h = ((a, h[0][1]), E::Y(h[0][0]), h[2] + 1); a.n = 1; return h; }
fn twice(A a, string s) -> ((A, string), E, int) { return ((a, s), E::Y(new A(a.n, s)), a.n); }
fn may_g(int n, A a) -> Option<(A, int, string)> { if n % 2 == 0 { return None; } return Some((a, n, a.s)); }
fn more_g(Vec<(A, int, string)> v, A a) { v.push((a, a.n, "m")); a.n += 1; v[0] = (a, 1, v[v.len() - 1][2]); }
fn more(Vec<A> v, A a) { v.push(a); a.n = a.n + 1; v[0].s = a.s; }
fn turn(Vec<A> v) { let a = v[0]; v[0] = v[v.len() - 1]; v[v.len() - 1] = a; a.n = 77; }
fn same(Vec<A> v) -> Vec<A> { return v; }
fn down(int n, A a, string s, Option<A> o) -> A {
    if n <= 0 { return o ?? a; }
    let b = a;
    b.n += n;
    if n % 3 == 0 { return down(n - 1, b, format("%i%s", n, s), Some(a)); }
    return match o { Option::Some(c) => down(n - 2, c, s + "d", None), Option::None => down(n - 1, new A(a.n, s), a.s, Some(b)) };
}
fn deeper(int n, Vec<A> v, A a) -> int { if n <= 0 || v.len() > 9 { return v.len(); } v.push(a); a.n += 1; return deeper(n - 1, v, a); }
fn piece(string s, int from, int to) -> string {
    return match slice_bytes(s, from, to) { Result::Ok(t) => t, Result::Err(StringError::NotCharBoundary) => "cut", Result::Err(_) => "bad" };
}
fn bytes(string s, int x) -> string {
    let b = to_bytes(s);
    let c = b;
    b.push((x % 60 + 40) as byte);
    if x == 7 { c.push(255); }
    return match from_bytes(b) { Result::Ok(t) => t, Result::Err(_) => "b" } + match from_bytes(c) { Result::Ok(t) => t, Result::Err(_) => "c" };
}
fn show_m(HashMap<string, A> m) -> string { return format("%i%v", m.len(), m.keys()) + all_a(m.values()); }
fn show_q(HashMap<Q, Vec<A>> m) -> string { let t = format("%i%v", m.len(), m.keys()); for v in m.values() { t = t + all_a(v); } return t; }
fn show_c(HashMap<C, E> m) -> string { return format("%i%v", m.len(), m.keys()) + all_e(m.values()); }
fn set(HashMap<string, A> m, string k, A a) -> int { a.n += 1; m.insert(k, a); a.n += 1; return m.len(); }
fn with(HashMap<string, A> m, string k, A a) -> HashMap<string, A> { m.insert(k, a); return m; }
class Maps { pub m: HashMap<string, A>, pub q: HashMap<Q, Vec<A>>, }
fn view(A a, B b) -> int { return a.n * 3 + b.a.n; }
"""
PANICS = """fn shown(string s) -> int { let _ = print(s + "\\n"); return 0; }
fn run(unit -> int body) {
    match scope(fn (Scope s) use (body) { let _ = s.spawn(body); 0 }) {
        Result::Err(TaskError::Panicked(m)) => { let _ = print(m + "\\n"); },
        Result::Ok(_) => {},
        default => { let _ = print("other\\n"); },
    }
}
"""
PLAIN = """fn shown(string s) -> int { let _ = print(s + "\\n"); return 0; }
fn run(unit -> int body) { let _ = body(); }
"""
SPELLED = {"O": ": Option<A>", "V": ": Vec<A>", "W": ": Vec<E>", "T": ": Vec<string>", "I": ": Vec<(A, int, string)>", "K": ": Tree<A>", "J": ": Vec<((A, string), E, int)>"}
# What the elements of each kind of Vec are.
OF = {"V": "A", "W": "E", "T": "S", "I": "G", "J": "H"}


class Function:
    """The body of one function; `names` has the locals in scope by type."""

    def __init__(self, r):
        self.r = r
        self.names = {k: [] for k in "ABDEFGHIJKLMOPSVWT"}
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
        if self.names["P"] and self.r.random() < 0.3:
            return f"{self.one('P')} {self.r.choice(['==', '!='])} ({self.value_p()})"
        if self.names["P"] and self.r.random() < 0.3:
            left, right = (f"({self.value_s(0)}, {self.int()}, {self.one('P')})" for _ in range(2))
            return f"{left} {self.r.choice(['==', '!='])} {right}"
        return f"{self.int()} % {self.r.randint(2, 4)} == {self.r.randint(0, 1)}"

    def value_s(self, deep=2):
        some = ['"q"', '"w"']
        if self.names["A"]:
            some += [self.one("A") + ".s", self.one("A") + ".show()"]
        if self.names["B"]:
            some.append(self.one("B") + ".t")
        if self.names["S"]:
            some.append(self.one("S"))
        if self.names["M"]:
            some += [self.one("M") + self.r.choice([".item", ".get()"])] * 2
        if deep:
            some.append(f"{self.value_s(0)} + {self.value_s(0)}")
            some += [f"id({self.value_s(0)})", f"flip({self.int()}, {self.value_s(0)})[0]", f"at([{self.value_s(0)}], {self.int()}, {self.value_s(0)})"]
            some += [self.format(), self.format(), f"bytes({self.value_s(0)}, {self.int()})", f"piece({self.value_s(0)}, 0, {self.int()} % 3)"]
        return self.r.choice(some)

    def format(self):
        text, given = "", []
        for _ in range(self.r.randint(0, 4)):
            spec, value = self.r.choice([("%s", None), ("%s", None), ("%v", None), ("%i", 0), ("%v", 0), ("%x", 0), ("%u", 0), ("%b", 0), ("%z", 1), ("%f", 2), ("%%", 3)])
            text += self.r.choice(["", "", "-", "é"]) + spec
            if value != 3:
                given.append({None: self.value_s(0), 0: self.int(), 1: f"({self.int()} < {self.int()})", 2: f"({self.int()} as float / 4.0)"}[value])
        return "format(" + ", ".join([f'"{text}"', *given]) + ")"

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

    def given_a(self):
        """An `A` for a function that writes it."""
        p = self.place_a()
        return p if p and self.r.random() < 0.7 else f"new A({self.int()}, {self.value_s(1)})"

    def value_a(self, deep=2):
        some = [f"new A({self.int()}, {self.value_s(1)})"]
        if p := self.place_a():
            some += [p] * 4 + [p + ".me()", p + ".twin()"]
        if q := self.place_b():
            some.append(q + ".first()")
        if self.names["L"]:
            some += [self.one("L") + self.r.choice([".item", ".get()"])] * 2
        if self.names["K"]:
            some.append(f"top({self.one('K')}, {self.made_a()})")
        if self.names["F"]:
            some.append(f"in_f({self.one('F')}, new A(3, {self.value_s(0)}))")
        if self.names["G"]:
            some += [self.one("G") + "[0]"] * 2
        if self.names["H"]:
            some += [self.one("H") + "[0][0]"] * 2
        if deep:
            some.append(f"pick({self.test()}, {self.value_a(0)}, {self.value_a(0)})")
            some.append(f"if {self.test()} {{ {self.made_a()} }} else {{ {self.made_a()} }}")
            some.append(f"get({self.int()}) ?? {self.made_a()}")
            some += [f"id({self.value_a(0)})", f"flip({self.value_a(0)}, {self.int()})[1]", f"at([{self.value_a(0)}, {self.made_a()}], {self.int()}, {self.value_a(0)})"]
            some.append(f"down({self.int()}, {self.given_a()}, {self.value_s(0)}, {self.value_o()})")
            if self.names["E"]:
                some.append(f"match {self.one('E')} {{ E::Y(z) => z.me(), default => {self.made_a()} }}")
            if self.names["O"]:
                some.append(f"match {self.one('O')} {{ Option::Some(z) => z.me(), Option::None => {self.made_a()} }}")
        return self.r.choice(some)

    def value_b(self, deep=2):
        parts = [self.value_a(0), self.value_o(), self.value_e(), self.value_r(), self.int(), self.value_s(1), self.value_v(), self.value_w(), self.value_f(), self.value_g(0), self.value_h(0)]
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

    def value_vec(self, kind):
        many = self.r.randint(0, 3)
        made = [self.value(OF[kind]) for _ in range(many)]
        some = [f"[{', '.join(made)}]" if many else "Vec::new()"]
        if kind in "TIJ":
            return self.r.choice(some + self.names[kind])
        return self.held(some, kind, {"V": ".v", "W": ".w"}[kind])

    def value_v(self):
        some = [f"same({self.one('V')})"] if self.names["V"] else []
        return self.r.choice([self.value_vec("V")] * 3 + some)

    def value_w(self):
        return self.value_vec("W")

    def value_t(self):
        return self.value_vec("T")

    def value_i(self):
        return self.value_vec("I")

    def value_j(self):
        return self.value_vec("J")

    def value_g(self, deep=1):
        some = [f"({self.value_a(0)}, {self.int()}, {self.value_s(1)})"]
        if deep:
            some += [f"next_g({self.value_g(0)})", f"may_g({self.int()}, {self.value_a(0)}) ?? ({self.made_a()}, 1, \"d\")"]
        return self.held(some, "G", ".g")

    def value_h(self, deep=1):
        some = [f"(({self.value_a(0)}, {self.value_s(1)}), {self.value_e()}, {self.int()})", f"twice({self.value_a(0)}, {self.value_s(0)})"]
        if deep:
            h, a = self.value_h(0), self.given_a()
            if a.split(".")[0] in h:
                # What `h` holds would show the write: see #3817.
                a = "new A(4, \"h\")"
            some.append(f"next_h({h}, {a})")
        return self.held(some, "H", ".h")

    def vec(self):
        """A place with a Vec, and its kind."""
        some = [(n, k) for k in "VWTIJ" for n in self.names[k]]
        if q := self.place_b():
            some += [(q + ".v", "V"), (q + ".w", "W")]
        return self.r.choice(some) if some else (None, None)

    def write_vec(self):
        p, kind = self.vec()
        if not p:
            return []
        value = self.value(OF[kind])
        at = self.r.choice(["0", f"{p}.len() - 1", str(self.r.randint(0, 2))])
        some = [f"{p}.push({value});"] * 3 + [f"{p}.insert(0, {value});", f"{p}.clear();", f"{p} = {self.value(kind)};"]
        some += [f"{p}[{at}] = {value};"] * 2 + [f"{p}[{at}] = {p}[0];", f"{p}.push({p}[{at}]);"]
        if kind == "V":
            some += [f"{p}[{at}].bump({self.int()});", f"{p}[{at}].s = {self.value_s()};", f"{p}[{at}].n += 1;"]
            some += [f"more({p}, {self.given_a()});", f"turn({p});", f"acc = acc + deeper(3, {p}, {self.given_a()}).show();", f"touch({p}[{at}]);", "OLD", "TAKE"]
        if kind == "I":
            some += [f"more_g({p}, {self.given_a()});"] * 2
        line = self.r.choice(some)
        if line in ("OLD", "TAKE"):
            name = self.fresh("O" if line == "OLD" else "A")
            if line == "OLD":
                self.names["O"].append(name)
                return [f"let {name} = {p}.{self.r.choice(['pop()', 'remove(0)'])};"]
            line = f"let {name} = {p}[{at}];"
            safe = f"if {p}.len() == 0 {{ {p}.push({self.made_a()}); }}"
            self.names["A"].append(name)
            return [safe, line] if at == "0" else [line]
        # Most of the time the index is one of the Vec's.
        if "[" in line and self.r.random() < 0.9:
            need = 0 if at != "2" and at != "1" else int(at)
            return [f"if {p}.len() > {need} {{ {line} }}"]
        return [line]

    def value_o(self):
        return self.held(["Option::None", f"Option::Some({self.value_a(0)})", f"get({self.int()})"], "O", ".o")

    def value_e(self):
        return self.held(["E::Z", f"E::X({self.int()})", f"E::Y({self.value_a(0)})", f"E::S({self.value_s(1)})"], "E", ".e")

    def value_f(self, deep=1):
        some = ["F::U", f"F::M({self.value_a(0)}, {self.int()})", f"F::N({self.value_s(1)}, {self.value_e()}, {self.value_a(0)})"]
        some += [f"F::V {{ a: {self.value_a(0)}, s: {self.value_s(0)}, v: {self.value_vec('V')} }}", f"F::K({self.value_e()})", f"F::T({self.value_g(0)}, {self.int()})", f"F::O({self.value_o()})"]
        if deep:
            some += [f"F::R({self.value_f(0)}, {self.value_f(0)})", f"turned({self.value_f(0)})"]
        return self.held(some, "F", ".f")

    def value_p(self, deep=2):
        some = ["P::N", f"P::I({self.int()})", f"P::S({self.value_s(1)})", f"P::W({self.value_s(0)}, {self.int()})"] + self.names["P"]
        if deep:
            some += [f"P::B({self.value_p(deep - 1)}, {self.value_p(deep - 1)})", f"both_p({self.value_p(deep - 1)})"]
        return self.r.choice(some)

    def value_r(self):
        some = [f"Result::Ok({self.value_a(0)})", f"Result::Err({self.value_s(1)})", f"chk({self.int()}, {self.value_a(0)})"]
        return self.held(some, None, ".r")

    def value_l(self, kind="L"):
        x = self.value_a(0) if kind == "L" else self.value_s(0)
        some = [f"Box::of({x})", f"new Box({x}, Option::None, Vec::new(), {self.int()})", f"id(Box::of({x}))"]
        return self.r.choice(some + self.names[kind] * 2)

    def value_m(self):
        return self.value_l("M")

    def value_k(self, deep=2):
        some = ["Tree::Leaf", f"Tree::One({self.value_a(0)})"] + self.names["K"]
        if deep:
            some += [f"grow({self.value_k(deep - 1)}, {self.value_a(0)})"] * 2
            some.append(f"Tree::Node({self.value_k(deep - 1)}, {self.value_a(0)}, {self.value_k(deep - 1)})")
        return self.r.choice(some)

    def write_box(self):
        kind = self.r.choice([k for k in "LM" if self.names[k]] or ["L"])
        if not self.names[kind]:
            return []
        b, x = self.one(kind), self.value("A" if kind == "L" else "S")
        some = [f"{b}.item = {x};", f"{b}.turn();", f"{b}.all.push({x});", f"fill({b}.all, {x}, {self.r.randint(1, 4)});", f"{b}.old = Option::Some({x});", "PUT", "PUT", "BOTH"]
        if kind == "L":
            some += [f"{b}.item.n += 1;", f"{b}.item.bump({self.int()});", f"touch({b}.item);", f"for z in {b}.all {{ z.n += 1; {b}.n += z.n; }}"]
        line = self.r.choice(some)
        if line in ("PUT", "BOTH"):
            line = f"{b}.put({x})" if line == "PUT" else f"{b}.both({self.int()}).both({self.value_s(0)}).item[0][0]"
            old = self.fresh("A" if kind == "L" else "S")
            self.names["A" if kind == "L" else "S"].append(old)
            return [f"let {old} = {line};"]
        return [line]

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
            some += [f"{q}.a = {self.value_a()};", f"{q}.o = {self.value_o()};", f"{q}.e = {self.value_e()};", f"{q}.f = {self.value_f()};", f"{q}.g = {self.value_g()};", f"{q}.h = {self.value_h()};"]
            some += [f"{q}.r = {self.value_r()};", f"{q}.t = {self.value_s()};", f"{q}.take({self.value_a()});"]
            some += [f"{q}.maybe({self.value_o()});", f"{q}.deep({self.int()});", f"{q}.swap({self.value_e()});"]
            if self.names["A"]:
                some += [f"{q}.add({self.one('A')});", f"both({self.one('A')}, {q});", f"acc = acc + view({self.one('A')}, {q}).show();"]
        if self.names["D"]:
            d = self.one("D")
            some += [f"{d}.b = {self.value_b()};", f"{d}.c = {self.value_b()};", f"dig({d}, {self.given_a()});"]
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
        kind = self.r.choice("AABBDEFFGGHHIJKKLLMOPSVVWT")
        if what < 0.25:
            value, name = self.value(kind), self.fresh(kind)
            self.names[kind].append(name)
            return [f"let {name}{SPELLED.get(kind, '')} = {value};"]
        if what < 0.35 and self.names[kind]:
            return [f"{self.one(kind)} = {self.value(kind)};"]
        if what < 0.6:
            return self.write()
        if what < 0.66:
            return self.write_box()
        if what < 0.77:
            return self.write_vec()
        if what < 0.79 and self.names["G"]:
            a, n, s = self.fresh("A"), self.fresh("i"), self.fresh("S")
            of = self.one("G")
            self.names["A"].append(a)
            self.names["S"].append(s)
            return [f"let ({a}, {n}, {s}) = {of};", f"{a}.n += {n};"]
        if what < 0.85 and deep:
            head = f"if {self.test()} {{"
            return [head, *self.block(deep - 1, self.r.randint(1, 3)), "} else {", *self.block(deep - 1, self.r.randint(1, 2)), "}"]
        if what < 0.89 and deep and self.vec()[0]:
            p, kind = self.vec()
            z = self.fresh(OF[kind])
            self.names[OF[kind]].append(z)
            body = self.block(0, self.r.randint(1, 3))
            self.names[OF[kind]].remove(z)
            turns = self.r.random()
            if turns < 0.2:
                return [f"for {z} in new Bag({p}) {{", *body, "}"]
            if turns < 0.4:
                return [f"for {z} in new Walk({p}, {self.r.randint(0, 1)}) {{", *body, "}"]
            if turns < 0.5:
                return ["{", f"let w = new Walk({p}, 0);", f"for {z} in w {{", *body, "    break;", "}", f"acc = acc + gather(w).len().show() + w.at.show();", "}"]
            if turns < 0.6 and p != "self.v":
                return [f"{p} = gather(new Walk({p}, 0));"]
            if turns < 0.7 and kind == "V":
                return ["{", f"let w = new Steps({self.value_a()}, 3);", f"for {z} in w {{", *body, "}", "acc = acc + w.a.show() + first_of(w, w.a).show();", "}"]
            return [f"for {z} in {p} {{", *body, "}"]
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
        return [f"acc = acc + {dict(E=f'of({name})', F=f'off({name})', P=f'text({name})', S=name, V=f'all_a({name})', W=f'all_e({name})', T=f'all_s({name})', G=f'of_g({name})', H=f'of_h({name})', I=f'all_g({name})', J=f'all_h({name})', K=f'tree_a({name})', L=f'box_a({name})', M=f'box_s({name})').get(kind, name + '.show()')};"]

    def text(self, name):
        lines = ['let acc = "";']
        for _ in range(self.r.randint(8, 20)):
            lines += self.statement(2)
        for kind, names in self.names.items():
            for n in names:
                lines += self.show(n, kind)
        return f"fn {name}(int x) -> string {{\n    " + "\n    ".join(lines) + "\n    return acc;\n}\n"


def extra(r, i):
    """A function about traits: comparing, showing and adding values of derived types."""
    def q():
        return r.choice([f"new Q({num()}, {word()}, {r.choice(['None', f'Some({num()})'])})", "a", "b", "(a + b)", "most(a, b)", "a.me()"])
    def num():
        return r.choice(["x", "a.n", "b.n", str(r.randint(0, 3))])
    def word():
        return r.choice(['"u"', '"v"', "a.s", "b.s"])
    def c():
        return r.choice(["C::Low", f"C::At({num()}, {word()})", f"C::Of({q()})", f"C::Two {{ a: {num()}, b: {word()} }}", "c", "d", "most(c, d)"])
    def line():
        two = r.choice([q, c])
        l, m = two(), two()
        sign = r.choice(["==", "!=", "<", "<=", ">", ">="])
        kind = r.choice("ABCDEFGHIJK")
        if kind == "A":
            return f"acc = acc + ({l} {sign} {m}).show();"
        if kind == "B":
            return f'acc = acc + format("%v %v %v", {l}, ({num()}, {m}), Some({l}));'
        if kind == "C":
            t = "Q" if two is q else "C"
            return f"{{ let v: Vec<{t}> = [{l}, {m}, {l}]; acc = acc + total(v).show() + alike(v, {m}).show() + format(\"%v\", v); }}"
        if kind == "D":
            return f"acc = acc + ({l}.hash() == {m}.hash()).show();"
        if kind == "E":
            return f"acc = acc + told({l}, Some({m}));"
        if kind == "F":
            return f"acc = acc + (Some({l}) == Some({m})).show() + (({l}, {num()}) == ({m}, 1)).show();"
        if kind == "G":
            return f"acc = acc + (g {r.choice(['==', '!='])} h).show(); g.x = {q()}; h.c = {c()};"
        if kind == "H":
            return f"a = {q()};"
        if kind == "I":
            return f"{{ let z = {q()}; z.n += 1; b = z + a; h.all.push(z); }}"
        if kind == "K":
            return f'j = new J({num()}, {word()}); acc = acc + (j {sign} k).show() + most(j, k).show(); k = j; j.n += 1;'
        return f"d = {c()};"
    body = "\n    ".join(line() for _ in range(r.randint(6, 14)))
    return f"""fn t{i}(int x) -> string {{
    let acc = "";
    let a = new Q(x, "a", None);
    let b = new Q(1, "b", Some(x));
    let c = C::At(x, "c");
    let d = C::Of(b);
    let g = new G(a, [a], c);
    let j: J = Default::default();
    let k = new J(x, "a");
    let h = new G(b, [b, a], d);
    {body}
    return acc + a.show() + b.show() + c.show() + d.show();
}}
"""


def maps(r, i):
    """A function about maps: writing to them, to what they give, and to their copies."""
    def num():
        return r.choice(["x", "a.n", "b.n", str(r.randint(0, 5))])
    def word():
        return r.choice(['"u"', '"v"', '"w"', "a.s", "b.s", f"{num()}.show()"])
    def a():
        return r.choice([f"new A({num()}, {word()})", "a", "b", f"{m()}.get_or({word()}, a.me())"])
    def q():
        return f"new Q({num()} % 3, {word()}, None)"
    def c():
        return r.choice(["C::Low", f"C::At({num()} % 3, {word()})", f"C::Of({q()})"])
    def e():
        return r.choice(["E::Z", f"E::X({num()})", f"E::Y({a()})", f"E::S({word()})"])
    def m():
        return r.choice(["m", "n", "o.m"])
    def p():
        return r.choice(["p", "o.q"])
    def line():
        return r.choice([
            lambda: f"{m()}.insert({word()}, {a()});",
            lambda: f"acc = acc + {m()}.insert({word()}, {a()}).show();",
            lambda: f"{m()}.remove({word()});",
            lambda: f"{m()} = {m()};",
            lambda: f"a = {a()}; a.n += 1;",
            lambda: f"b = {m()}.or_insert({word()}, {a()}); b.n += 1;",
            lambda: f"{m()}.and_update({word()}, {a()});",
            lambda: f"acc = acc + set({m()}, {word()}, {r.choice(['a', 'b', 'new A(1, "n")'])}).show();",
            lambda: f"{{ let z = {m()}; {m()}.insert({word()}, {a()}); acc = acc + show_m(z); }}",
            lambda: f"acc = acc + show_m(with({r.choice(['m', 'n'])}, {word()}, {a()}));",
            lambda: f"{{ let v = {p()}.get_or({q()}, Vec::new()); v.push({a()}); {p()}.insert({q()}, v); v.push(b); }}",
            lambda: f"{p()} = {p()};",
            lambda: f"{p()}.remove({q()});",
            lambda: f"s.insert({c()}, {e()});",
            lambda: f"acc = acc + s.contains({c()}).show() + of(s.get_or({c()}, {e()}));",
            lambda: f"for i in 0..{r.randint(3, 40)} {{ m.insert((i * 7 % 30).show(), new A(i, \"i\")); if i % 3 == 0 {{ m.remove((i % 9).show()); }} }}",
            lambda: f"for i in 0..{r.randint(3, 40)} {{ k.insert(i * {num()} % 11, i); }} k.remove({num()}); acc = acc + format(\"%v%v\", k.keys(), k.values());",
            lambda: f"if {num()} > 2 {{ {m()}.clear(); }}",
            lambda: f"for z in {m()} {{ z.value.n += {num()}; acc = acc + z.key + z.value.show(); }}",
            lambda: f"for z in {p()} {{ z.value.push({a()}); acc = acc + z.key.show() + z.value.len().show(); }}",
            lambda: f"for z in s {{ if z.key < {c()} {{ continue; }} acc = acc + of(z.value); }}",
        ])()
    body = "\n    ".join(line() for _ in range(r.randint(8, 18)))
    return f"""fn m{i}(int x) -> string {{
    let acc = "";
    let a = new A(x, "a");
    let b = new A(1, "b");
    let m: HashMap<string, A> = HashMap::new();
    let n = m;
    let p: HashMap<Q, Vec<A>> = HashMap::new();
    let s: HashMap<C, E> = HashMap::new();
    let k: HashMap<int, int> = HashMap::new();
    let o = new Maps(m, p);
    {body}
    return acc + a.show() + b.show() + show_m(m) + show_m(n) + show_m(o.m) + show_q(p) + show_q(o.q) + show_c(s);
}}
"""


def values(r, i):
    """A function about functions as values: what they hold, change, take and give.
    What `pinned` does ends in `log`: see #3819 for one that returns a string."""
    def num():
        return r.choice(["x", "a.n", "b.n", str(r.randint(0, 5))])
    def word():
        return r.choice(['"u"', '"v"', "a.s", "b.s", f"{num()}.show()"])
    def a():
        return r.choice([f"new A({num()}, {word()})", "a.me()", "b.me()", f"o.f({num()})", f"h({num()})"])
    def e():
        return r.choice(["E::Z", f"E::X({num()})", f"E::Y({a()})", f"E::S({word()})", "e"])
    def held():
        return r.sample(["a", "b", "e", "t", "u", "w", "v", "o", "h"], r.randint(0, 5))
    def of_int(but=""):
        """An `int -> A`. One for `o.f` does not capture `o`: see #3818."""
        use = [x for x in held() if x != but]
        steps = []
        if "a" in use:
            steps += ["a.n += i;", "a.s = a.s + \"!\";", "z = a;", "return a;"]
        if "b" in use:
            steps += ["let c = b; c.n += 1; z.n += b.n;", "z = b; z.n += 2;"]
        if "e" in use:
            steps += ["z.n += of(e).len();", "e = E::Y(z);"]
        if "t" in use:
            steps += ["z.n += t[1]; z.s = t[0].s;", "t = (z, i, t[2]);"]
        if "u" in use:
            steps += ["z.n += match u { Ok(q) => q, Err(q) => q.len() };", "u = Err(z.s);"]
        if "w" in use:
            steps += ["z.s = w;", "if let Some(q) = w0(w) { z.n += q; }"]
        if "v" in use:
            steps += ["v.push(z); z.n += v.len();", "if v.len() > 0 { v[0].n += 1; z = v[0]; }"]
        if "o" in use:
            steps += ["o.a.n += 1; z.n += o.a.n;", "z = o.f(z.n);"]
        if "h" in use:
            steps += ["z = h(i);", "{ let y = h(1); y.n += 1; z.n += y.n; }"]
        body = " ".join(r.choice(steps) for _ in range(r.randint(1, 4)) if steps)
        use = f" use ({', '.join(use)})" if use else ""
        return f"fn (int i){use} {{ let z = new A(i, \"z\"); {body} return z; }}"
    def fa(given=""):
        """An `A -> A` that does not capture the value it is called with in the
        same line: the Rust compiler lets it see the write (#3816)."""
        return r.choice([f for f in [
            "touched", "same_a", "(touched)", "fn (A q) => q", "fn (A q) { q.n += 1; return q; }",
            "fn (A q) use (a) { a.n += q.n; return a; }", "fn (A q) use (b) => b",
            "fn (A q) use (v) { v.push(q); q.n += v.len(); return v[0]; }",
        ] if not given or f"use ({given})" not in f])
    def line():
        return r.choice([
            lambda: f"h = {of_int()};",
            lambda: f"o.f = {r.choice([of_int("o"), 'h'])};",
            lambda: f"let g = {of_int()}; acc = acc + g({num()}).show() + g({num()}).show(); h = g;",
            lambda: f"o.all.push({r.choice(['h', 'o.f', of_int()])});",
            lambda: "for g in o.all { a = g(a.n); }",
            lambda: f"acc = acc + o.f({num()}).show() + h({num()}).show();",
            lambda: f"{{ let c = {a()}; let d = c; let g = {fa()}; let k = g(c); k.n += 1; acc = acc + c.show() + d.show() + k.show(); }}",
            lambda: f"a = passed({fa("b")}, b);",
            lambda: f"b = passed(chain({fa("a")}, {fa("a")}), a);",
            lambda: f"acc = acc + shown_o(fn (int i) use (x) => if i > x {{ Some(i) }} else {{ None }}, {num()});",
            lambda: f"acc = acc + shown_r({r.choice(['lone', 'fn (string s) use (x) { if s.len() > x { return Err(s); } return Ok(x); }'])}, {word()});",
            lambda: f"t = pair_e(fn (E q) use (a, b, x) => (a, x + of(q).len(), {word()}), {e()});",
            lambda: f"e = to_e(fn (A q, int k) => {r.choice(['E::Y(q)', 'E::X(q.n + k)', 'E::S(q.s)', 'E::Z'])}, a.me(), {num()});",
            lambda: f"acc = acc + Some({num()}).map(fn (int q) use (a) => a.n + q).unwrap_or({num()}).show();",
            lambda: f"a = Some({a()}).map(touched).unwrap_or_else(fn () use (b) => b);",
            lambda: f"acc = acc + match lone({word()}).map(fn (int q) use (a) {{ a.n += q; return a; }}) {{ Ok(q) => q.show(), Err(s) => s }};",
            lambda: f"b = Some({num()}).map_or(b.me(), fn (int q) use (a) {{ a.n = q; return a; }});",
            lambda: f"b.n = match lone({word()}).map_err(fn (string s) => s.len()) {{ Ok(q) => q, Err(q) => q * 100 }};",
            lambda: f"a = {a()}; a.n += 1;",
            lambda: f"{{ let log = new Log(\"\"); pinned({r.choice(['kept', 'kept_too', 'kept_in', 'fn (Calls c, A q) { c.a = q; return new A(1, q.s); }'])}, o, {r.choice(['a', 'b', 'o.a', 'v[0]', 'new A(3, w)'])}, log); acc = acc + log.t + o.a.show(); }}",
            lambda: f"let f = ident; let z = f({a()}); z.n += f({num()}); acc = acc + f({word()}) + of(f({e()})) + z.show();",
            lambda: f"let f = joined; let g = f; acc = acc + f({num()}, {num()}) + g({a()}, {a()}) + f({word()}, {word()});",
            lambda: f"let f = two; let z = f({a()}); let c = z[0]; c.n += 1; let y = f({num()}); acc = acc + c.show() + z[0].show() + z[1].show() + (y[0] + y[1]).show();",
            lambda: "v.push(b); b.n += 1;",
            lambda: f"u = lone({word()}); w = {word()};",
        ])()
    lines = []
    for _ in range(r.randint(8, 16)):
        text = line()
        lines.append(f"{{ {text} }}" if text.startswith("let ") else text)
    body = "\n    ".join(lines)
    return f"""fn v{i}(int x) -> string {{
    let acc = "";
    let a = new A(x, "a");
    let b = new A(1, "b");
    let e = E::Y(a);
    let t = (b, x, "t");
    let u: Result<int, string> = Ok(x);
    let w = "w";
    let v: Vec<A> = [a];
    let h = fn (int i) use (a) => a;
    let o = new Calls(h, [h], b);
    {body}
    return acc + a.show() + b.show() + of(e).show() + t[0].show() + t[1].show() + t[2] + w + v.len().show() + o.a.show() + h(2).show();
}}
"""


def defers(r, i):
    """A function with defers: in blocks and loops, left by every way, panics too."""
    names = ["a", "b", "v", "e", "t", "w", "n"]
    def num():
        return r.choice(["x", "a.n", "b.n", "n", "v.len()", str(r.randint(0, 5))])
    def word():
        return r.choice(['"u"', "w", "a.s", f"{num()}.show()", "t[0].s"])
    def a():
        return r.choice(["a", "b", "t[0]", f"new A({num()}, {word()})", "a.me()"])
    def e():
        return r.choice(["E::Z", f"E::X({num()})", f"E::Y({a()})", f"E::S({word()})", "e"])
    def change():
        return r.choice([
            lambda: f"a = {a()};",
            lambda: "b.n += 1;",
            lambda: f"b = {a()};",
            lambda: f"a.bump({num()});",
            lambda: f"v.push({a()});",
            lambda: "if v.len() > 1 { v[0] = v[1]; v[1].n += 2; }",
            lambda: f"e = {e()};",
            lambda: "match e { E::Y(q) => { b = q; b.n += 1; }, E::S(q) => { w = q; }, default => { e = E::Y(b); }, }",
            lambda: f"t = ({a()}, {num()}, {word()});",
            lambda: f"w = {word()} + \"-\";",
            lambda: "if w.len() > 12 { w = \"w\"; }",
            lambda: f"n = ({num()} + 1) % 50;",
        ])()
    def tell(tag):
        return f'let _ = print("{tag}" + a.show() + b.show() + all_a(v) + of(e) + of_g(t) + w + n.show() + "\\n");'
    def defer(tag):
        steps = " ".join(change() for _ in range(r.randint(0, 3)))
        # Assigning a copy is an error: nothing reads it after the defer.
        use = ", ".join(f"mut {k}" if r.random() < 0.5 or f" {k} = " in " " + steps else k for k in names)
        return f"defer use ({use}, x) {{ {steps} {tell(tag)} }}"
    def leave(loop):
        some = [f"let _ = v[{num()}];", f"n += lone({word()})?;", 'if n % 7 == 3 { raise "seven"; }', f"if {num()} % 5 == 1 {{ return w; }}"]
        if loop:
            some += [f"if {num()} % 3 == 1 {{ continue; }}", f"if {num()} % 4 == 2 {{ break; }}"] * 2
        return r.choice(some)
    count = [0]
    def block(deep, loop):
        lines = []
        for _ in range(r.randint(2, 6)):
            what = r.random()
            if what < 0.3:
                count[0] += 1
                lines.append(defer(f"{count[0]}:"))
            elif what < 0.75:
                lines.append(change())
            elif what < 0.85:
                lines.append(leave(loop))
            elif deep:
                head = r.choice(["{", f"if {num()} % 2 == 0 {{", f"for k in 0..{r.randint(1, 4)} {{", "for q in v {"])
                body = block(deep - 1, loop or head.startswith("for"))
                if head == "for q in v {":
                    body = ["b = q;"] + body
                lines += [head, *("    " + line for line in body), "}"]
        return lines
    # The names outlive every block with a defer, so that one may assign them.
    body = "\n    ".join(["{", *("    " + line for line in block(2, False)), "}", tell("end ")])
    return f"""fn d{i}_(int x) -> Result<string, string> {{
    let a = new A(x, "a");
    let b = new A(1, "b");
    let v: Vec<A> = [a];
    let e = E::Y(a);
    let t = (b, x, "t");
    let w = "w";
    let n = x;
    {body}
    return w;
}}
fn d{i}(int x) -> string {{ return match d{i}_(x) {{ Ok(s) => "ok " + s, Err(s) => "err " + s }}; }}
"""


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("folder", type=Path)
    ap.add_argument("--from", dest="first", type=int, default=0, metavar="SEED", help="the first program's seed")
    ap.add_argument("--programs", type=int, default=20)
    ap.add_argument("--functions", type=int, default=25, help="how many a program has")
    ap.add_argument("--plain", action="store_true", help="without tasks, for programs `link` builds")
    args = ap.parse_args()
    args.folder.mkdir(parents=True, exist_ok=True)
    for seed in range(args.first, args.first + args.programs):
        r = random.Random(seed)
        functions = [Function(r).text(f"f{i}") for i in range(args.functions)]
        calls = [f"    run(fn () => shown(f{i}({x})));" for i in range(args.functions) for x in (0, 5)]
        functions += [extra(r, i) for i in range(args.functions // 3)]
        calls += [f"    run(fn () => shown(t{i}({x})));" for i in range(args.functions // 3) for x in (0, 1)]
        functions += [maps(r, i) for i in range(args.functions // 3)]
        calls += [f"    run(fn () => shown(m{i}({x})));" for i in range(args.functions // 3) for x in (0, 4)]
        functions += [values(r, i) for i in range(args.functions // 3)]
        calls += [f"    run(fn () => shown(v{i}({x})));" for i in range(args.functions // 3) for x in (0, 3)]
        functions += [defers(r, i) for i in range(args.functions // 3)]
        calls += [f"    run(fn () => shown(d{i}({x})));" for i in range(args.functions // 3) for x in (0, 3)]
        text = (TYPES.replace("use task::{scope, Scope, TaskError};\n", "") + PLAIN if args.plain else TYPES + PANICS) + "".join(functions) + "\nfn main() {\n" + "\n".join(calls) + "\n}\n"
        (args.folder / f"program_{seed}.coil").write_text(text)


if __name__ == "__main__":
    main()
