#!/usr/bin/env python3
"""Random Coil programs over data structures and numbers, with a reference model.

A second generator for `fuzz.py --gen data`. Where `gen.py` covers control
flow, integers and the core value semantics, this one aims at the library
types and numeric formatting:

- `HashMap<int, int>` and `HashMap<string, int>`: `insert` (and its result),
  `get`, `get_or`, `contains`, `remove`, `len`, `clear`, `or_insert`,
  `and_update`, `and_modify` with a lambda (and a captured value), the
  `entry` view, `keys` / `values` and `for e in m`, which visit entries in
  insertion order (the map's documented order, so a Python `dict` models
  it), copy-on-write (`let b = a`), maps in a class field and in a
  `Vec<HashMap<int, int>>`, a callee writing a map argument;
- `string`: `len`, byte `s[i]`, `+`, `==` / `<`, `trim`, case maps, `split`,
  `split_once`, `find` / `rfind`, `contains`, `starts_with` / `ends_with`,
  `replace_all` / `replace_first`, `repeat`, `pad_left` / `pad_right`,
  `chars`, `char_at`, `slice`, `join`, `parse_int` and `format("%i")`;
- `float`: `+ - * / %`, unary `-`, `**`, comparisons (NaN and signed zero
  included), `as int` (truncating and saturating), `int as float`, and its
  formatting (`%v`, `%f`, `show()`), which is Rust's shortest round-trip
  `{:?}`; `float32` arithmetic, conversions and formatting the same way;
- `Vec<int>` / `Vec<string>` / `Vec<float>`: `push`, `pop`, `insert` (and its
  out-of-range panic), `remove`, `clear`, indexing (and its panic), `sort`,
  `reverse`, `contains`, `index_of`, `min`, `max`, `sum`, `==`, `for x in v`
  while `v` changes.

The programs carry their own copy of the stdlib code they use (`HashMap`
from `collections::map`, the `text` traits, `sort`, `parse_int`, the vector
traits), so they compile without `--root`, which `fuzz.py` does not pass;
`LIB` below says which stdlib commit it came from.

    python3 scripts/fuzz/gen_data.py --seed 7 --expect
"""

import argparse
import math
import os
import random
import re
import struct
import sys
from decimal import Decimal

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from gen import (INT_MAX, INT_MIN, BreakSignal, ContinueSignal, OutOfFuel,  # noqa: E402
                 Panic, chk, weighted)


class TooBig(Exception):
    pass


# ---------------------------------------------------------------- numbers


def _shortest(x):
    """(digits, exp10) of the shortest decimal that reads back as the double
    x > 0. Python's repr gives the digit count; between two equally near
    candidates Rust (and Coil) take the larger, repr the even one."""
    m, _, e = repr(x).partition("e")
    ip, _, fp = m.partition(".")
    d = int(ip + fp)
    exp10 = (int(e) if e else 0) - len(fp)
    while d % 10 == 0 and d:
        d //= 10
        exp10 += 1
    unit = Decimal(10) ** exp10
    diff = Decimal(x) - Decimal(d) * unit
    if diff > 0 and diff * 2 == unit and float(Decimal(d + 1) * unit) == x:
        d += 1
        while d % 10 == 0:
            d //= 10
            exp10 += 1
    return str(d), exp10


def f32(x):
    """x rounded to the nearest float32."""
    try:
        return struct.unpack("<f", struct.pack("<f", x))[0]
    except OverflowError:
        return math.copysign(math.inf, x)


def _shortest32(x):
    ex = Decimal(x)
    for n in range(1, 10):
        e = ex.adjusted() - n + 1
        unit = Decimal(10) ** e
        lo = int((ex / unit).to_integral_value(rounding="ROUND_FLOOR"))
        best = None
        for d in (lo, lo + 1):
            if f32(float(Decimal(d) * unit)) == x:
                dist = abs(Decimal(d) * unit - ex)
                if best is None or dist <= best[0]:
                    best = (dist, d)
        if best is not None:
            d = best[1]
            while d % 10 == 0 and d:
                d //= 10
                e += 1
            return str(d), e
    raise AssertionError(x)


def _layout(digits, exp10):
    n = len(digits)
    sci = exp10 + n - 1
    if sci >= 16 or sci < -4:
        return "%s%se%d" % (digits[0], "." + digits[1:] if n > 1 else "", sci)
    if exp10 >= 0:
        return digits + "0" * exp10 + ".0"
    k = -exp10
    if k >= n:
        return "0." + "0" * (k - n) + digits
    return digits[:n - k] + "." + digits[n - k:]


def fmt_float(x, single=False):
    """`format("%v", x)` of a float (or, with `single`, a float32)."""
    if x != x:
        return "NaN"
    if x == math.inf:
        return "inf"
    if x == -math.inf:
        return "-inf"
    sign = "-" if math.copysign(1.0, x) < 0 else ""
    x = abs(x)
    if x == 0.0:
        return sign + "0.0"
    return sign + _layout(*(_shortest32(x) if single else _shortest(x)))


def fdiv(a, b):
    if b == 0.0:
        if a != a or a == 0.0:
            return math.nan
        neg = (math.copysign(1.0, a) < 0) != (math.copysign(1.0, b) < 0)
        return -math.inf if neg else math.inf
    return a / b


def fmod(a, b):
    if a != a or b != b or math.isinf(a) or b == 0.0:
        return math.nan
    if math.isinf(b):
        return a
    return math.fmod(a, b)


def fmul(a, b):
    return a * b


def fpow(a, b):
    odd = b == int(b) and int(b) % 2 == 1 if not math.isinf(b) and b == b else False
    if a == 0.0 and b < 0:
        return math.copysign(math.inf, a) if odd else math.inf
    try:
        return math.pow(a, b)
    except ValueError:
        return math.nan
    except OverflowError:
        neg = a < 0 and b == int(b) and int(b) % 2 == 1
        return -math.inf if neg else math.inf


def f2i(x):
    if x != x:
        return 0
    if x >= 9.3e18:
        return INT_MAX
    if x <= -9.3e18:
        return INT_MIN
    return max(INT_MIN, min(INT_MAX, int(x)))


def parse_int(s):
    """conv::parse_int: ("Ok", n) or ("Err", msg)."""
    i = 0
    neg = False
    if s and s[0] in "+-":
        neg = s[0] == "-"
        i = 1
    if i >= len(s):
        return ("Err", "invalid integer")
    digits = s[i:]
    if any(c not in "0123456789" for c in digits):
        return ("Err", "invalid integer")
    v = int(digits)
    if neg:
        v = -v
    if v < INT_MIN or v > INT_MAX:
        return ("Err", "overflow")
    return ("Ok", v)


# ---------------------------------------------------------------- values


class VecV:
    __slots__ = ("a",)

    def __init__(self, a):
        self.a = list(a)


class MapV:
    __slots__ = ("d",)

    def __init__(self, d=None):
        self.d = dict(d or {})


class BagV:
    __slots__ = ("m", "v", "n")

    def __init__(self, m, v, n):
        self.m, self.v, self.n = m, v, n


class Lam:
    """`fn (int n) use (c) => n <op> c` as a value: op and the captured int."""

    __slots__ = ("op", "c")

    def __init__(self, op, c):
        self.op, self.c = op, c

    def __call__(self, n):
        if self.op == "+":
            return chk(n + self.c)
        if self.op == "-":
            return chk(n - self.c)
        return chk(n * self.c)


def cp(x):
    if isinstance(x, VecV):
        return VecV([cp(e) for e in x.a])
    if isinstance(x, MapV):
        return MapV(x.d)
    if isinstance(x, BagV):
        return BagV(cp(x.m), cp(x.v), x.n)
    return x


def check_size(x):
    if isinstance(x, str) and len(x) > 400:
        raise TooBig()
    if isinstance(x, VecV) and len(x.a) > 300:
        raise TooBig()
    if isinstance(x, MapV) and len(x.d) > 300:
        raise TooBig()
    return x


def feq(a, b):
    return a == b


def vec_eq(a, b):
    return len(a.a) == len(b.a) and all(x == y for x, y in zip(a.a, b.a))


def vec_index_of(v, x):
    for i, e in enumerate(v.a):
        if e == x:
            return ("Some", i)
    return ("None",)


def vec_min(v, want_max=False):
    if not v.a:
        return ("None",)
    best = v.a[0]
    for e in v.a[1:]:
        if (e > best) if want_max else (e < best):
            best = e
    return ("Some", best)


def vec_sum(v, zero):
    t = zero
    for e in v.a:
        t = chk(t + e) if isinstance(zero, int) else t + e
    return t


def coil_sort(v):
    """collections::sort, step by step: insertion sort over runs of 24, then
    bottom-up merges (so NaN lands where Coil puts it)."""
    a = list(v.a)
    b = list(v.a)
    n = len(a)
    run = 24
    lo = 0
    while lo < n:
        hi = min(lo + run, n)
        i = lo + 1
        while i < hi:
            x = a[i]
            j = i
            while j > lo and x < a[j - 1]:
                a[j] = a[j - 1]
                j -= 1
            a[j] = x
            i += 1
        lo = hi
    in_a = True
    width = run
    while width < n:
        pos = 0
        while pos < n:
            mid = min(pos + width, n)
            hi = min(pos + width + width, n)
            src, dst = (a, b) if in_a else (b, a)
            k = pos
            if mid >= hi or not (src[mid] < src[mid - 1]):
                while k < hi:
                    dst[k] = src[k]
                    k += 1
            else:
                x, y = pos, mid
                while x < mid and y < hi:
                    if src[y] < src[x]:
                        dst[k] = src[y]
                        y += 1
                    else:
                        dst[k] = src[x]
                        x += 1
                    k += 1
                while x < mid:
                    dst[k] = src[x]
                    x += 1
                    k += 1
                while y < hi:
                    dst[k] = src[y]
                    y += 1
                    k += 1
            pos = hi
        in_a = not in_a
        width += width
    return VecV(a if in_a else b)


def pad(s, width, fill):
    out = ""
    while len(s) + len(out) < width:
        out += fill
    return out


def str_index(s, i):
    if i < 0 or i >= len(s):
        raise Panic("index out of bounds")
    return ord(s[i])


def vec_index(v, i):
    if i < 0 or i >= len(v.a):
        raise Panic("index out of bounds")
    return v.a[i]


def ixm(i, n):
    if n == 0:
        raise Panic("division by zero")
    return i % n  # (i % n + n) % n with Coil's truncating %: Python's floor %


def slice_clamp(s, a, b):
    n = len(s)
    a = max(0, min(a, n))
    b = max(a, min(b, n))
    return s[a:b]


# ---------------------------------------------------------------- types

INT, BOOL, FLT, F32, STR = "int", "bool", "float", "float32", "string"
VI, VS, VF, MII, MSI, BAG, VM = "vi", "vs", "vf", "mii", "msi", "bag", "vm"
LAM = "lam"  # int -> int
MSS, MIF = "mss", "mif"  # maps whose values are not ints
OBJ = (VI, VS, VF, MII, MSI, BAG, VM, MSS, MIF)
TSRC = {INT: "int", BOOL: "bool", FLT: "float", F32: "float32", STR: "string",
        VI: "Vec<int>", VS: "Vec<string>", VF: "Vec<float>", MII: "HashMap<int, int>",
        MSI: "HashMap<string, int>", BAG: "Bag", VM: "Vec<HashMap<int, int>>", LAM: "int -> int",
        MSS: "HashMap<string, string>", MIF: "HashMap<int, float>"}
ELEM = {VI: INT, VS: STR, VF: FLT, VM: MII}


def show(t, x):
    """`format("%v", x)` of a value of type t."""
    if t == INT:
        return str(x)
    if t == BOOL:
        return "true" if x else "false"
    if t == FLT:
        return fmt_float(x)
    if t == F32:
        return fmt_float(x, True)
    if t == STR:
        return x
    if t in (VI, VS, VF):
        return "[" + ", ".join(show(ELEM[t], e) for e in x.a) + "]"
    if isinstance(t, tuple) and t[0] == "opt":
        return "None" if x[0] == "None" else "Some(%s)" % show(t[1], x[1])
    if isinstance(t, tuple) and t[0] == "res":
        return "%s(%s)" % (x[0], show(t[1] if x[0] == "Ok" else STR, x[1]))
    if isinstance(t, tuple) and t[0] == "pair":
        return "(%s, %s)" % (show(t[1], x[0]), show(t[2], x[1]))
    raise AssertionError(t)


# ---------------------------------------------------------------- AST


class E:
    """An expression: Coil text and its value on the model (`env` -> value).
    Object values are the model's objects themselves, so a callee that is
    passed one writes the caller's."""

    __slots__ = ("s", "ev")

    def __init__(self, s, ev):
        self.s, self.ev = s, ev


class S:
    """A statement: its lines (given the indent) and its run on the model."""

    __slots__ = ("lines", "run")

    def __init__(self, lines, run):
        self.lines, self.run = lines, run


def line(text, run):
    return S(lambda ind: [ind + text], run)


def block_lines(head, body, ind, tail="}"):
    out = [ind + head + " {"]
    for st in body:
        out += st.lines(ind + "    ")
    out.append(ind + tail)
    return out


def run_body(m, env, body):
    for st in body:
        m.tick()
        st.run(m, env)


class ReturnSig(Exception):
    def __init__(self, v):
        super().__init__()
        self.v = v


class Machine:
    def __init__(self, fuel):
        self.fuel = fuel
        self.out = []

    def tick(self, n=1):
        self.fuel -= n
        if self.fuel < 0:
            raise OutOfFuel()

    def emit(self, s):
        if len(self.out) > 400:
            raise TooBig()
        self.out.append(s)


class Fn:
    def __init__(self, name, params, ret, body, ret_e):
        self.name, self.params, self.ret, self.body, self.ret_e = name, params, ret, body, ret_e

    def lines(self):
        ps = ", ".join("%s %s" % (TSRC[t], n) for n, t in self.params)
        out = ["fn %s(%s) -> %s {" % (self.name, ps, TSRC[self.ret])]
        for st in self.body:
            out += st.lines("    ")
        out.append("    return %s;" % self.ret_e.s)
        out.append("}")
        return out

    def call(self, m, args):
        m.tick(5)
        env = {n: a for (n, _), a in zip(self.params, args)}
        try:
            run_body(m, env, self.body)
        except ReturnSig as r:
            return r.v
        return self.ret_e.ev(env)


class Program:
    def __init__(self, fns, main):
        self.fns, self.main = fns, main

    def src(self):
        out = [LIB]
        for f in self.fns:
            out += f.lines()
            out.append("")
        out.append("fn main() {")
        for st in self.main:
            out += st.lines("    ")
        out.append("}")
        return "\n".join(out) + "\n"

    def expect(self, fuel):
        m = Machine(fuel)
        try:
            run_body(m, {}, self.main)
        except Panic as p:
            return m.out, p.kind
        except (OutOfFuel, TooBig, RecursionError):
            return None
        return m.out, None


# ---------------------------------------------------------------- generator

KEYS_S = ["a", "b", "ab", "k", "key", "z9", "", "A", "ba", "a b"]
WORDS = ["a", "b", "c", "ab", "ba", "abc", " ", ",", "-", "x", "A", "B", "Ab", "1", "42", "-7", "0", "  a ", "a,b",
         "a-b-c", ",,", "hello", "HeLLo", "x y", "  ", "\\t"]
PIECES = ["a", "b", ",", "-", " ", "ab", "c", "A", "1", "9", "0"]
PATS = ["a", "b", ",", "-", " ", "ab", "ba", "aa", "x", "A", "1", "--", ", "]


def ilit(n):
    return "(%d)" % n if n < 0 else str(n)


def word_val(w):
    return w.replace("\\t", "\t")


def mark_noassign(scope, name, *more):
    s = scope
    while s is not None:
        for i, (n, t, fl) in enumerate(s.vars):
            if n == name:
                s.vars[i] = (n, t, tuple(fl) + ("noassign",) + more)
                return
        s = s.parent


class Scope:
    def __init__(self, parent=None):
        self.parent = parent
        self.vars = []  # (name, type, flags)

    def all(self):
        s, out = self, []
        while s is not None:
            out += s.vars
            s = s.parent
        return out


class Gen:
    def __init__(self, seed, size):
        self.r = random.Random(seed)
        self.size = size
        self.n = 0
        self.fns = []
        self.scope = Scope()
        self.loop = 0  # nesting of loops (for break / continue)
        self.in_for = False
        self.budget = 0  # statements left in the function being built
        self.risky = 0  # unguarded panicking ops left

    # -- helpers
    def fresh(self, p="v"):
        self.n += 1
        return "%s%d" % (p, self.n)

    def vars_of(self, t, flag=None):
        return [(n, fl) for n, tt, fl in self.scope.all() if tt == t and (flag is None or flag not in fl)]

    def var(self, t, flag=None):
        vs = self.vars_of(t, flag)
        if not vs:
            return None
        return self.r.choice(vs)[0]

    def chance(self, p):
        return self.r.random() < p

    def lit_int(self):
        r = self.r
        return r.choice([0, 1, 2, 3, -1, 5, 7, 10, -4, 12, 100, -30, r.randint(-20, 40)])

    # -- expressions
    def e(self, t, d=2):
        f = getattr(self, "e_" + t)
        return f(d)

    def e_int(self, d):
        r = self.r
        ch = [("lit", 3), ("var", 5 if self.vars_of(INT) else 0)]
        if d > 0:
            ch += [("bin", 5), ("len", 4), ("map", 4), ("idx", 3), ("f2i", 2), ("vecfn", 3), ("str", 3),
                   ("parse", 2), ("bag", 1), ("neg", 1), ("b2i", 1), ("lam", 2 if self.vars_of(LAM) else 0)]
        k = weighted(r, ch)
        if k == "lit":
            n = self.lit_int()
            return E("(%d)" % n if n < 0 else str(n), lambda env, n=n: n)
        if k == "var":
            name = self.var(INT)
            return E(name, lambda env, name=name: env[name])
        if k == "neg":
            a = self.e_int(d - 1)
            return E("(-%s)" % a.s, lambda env: chk(-a.ev(env)))
        if k == "lam":
            fname = self.var(LAM)
            a = self.e_int(d - 1)
            return E("%s(%s)" % (fname, a.s), lambda env: env[fname](a.ev(env)))
        if k == "b2i":
            b = self.e_bool(d - 1)
            return E("(%s as int)" % b.s, lambda env: 1 if b.ev(env) else 0)
        if k == "bin":
            op = r.choice(["+", "+", "-", "-", "*"])
            a, b = self.e_int(d - 1), self.e_int(d - 1)
            f = {"+": lambda x, y: x + y, "-": lambda x, y: x - y, "*": lambda x, y: x * y}[op]
            return E("(%s %s %s)" % (a.s, op, b.s), lambda env: chk(f(a.ev(env), b.ev(env))))
        if k == "len":
            t = r.choice([VI, VS, VF, MII, MSI, VM, STR, BAG])
            if t == BAG:
                o = self.e_obj(BAG)
                which = r.choice(["m", "v", "total"])
                if which == "total":
                    return E("%s.total()" % o.s,
                             lambda env: (lambda b: chk(b.n + len(b.v.a) + len(b.m.d)))(o.ev(env)))
                return E("%s.%s.len()" % (o.s, which),
                         lambda env: len(getattr(o.ev(env), which).a if which == "v" else o.ev(env).m.d))
            o = self.e(t, d - 1) if t == STR else self.e_obj(t)
            if t == STR:
                if self.chance(0.3):
                    return E("%s.char_len()" % o.s, lambda env: len(o.ev(env)))
                return E("%s.len()" % o.s, lambda env: len(o.ev(env)))
            if t in (MII, MSI):
                return E("%s.len()" % o.s, lambda env: len(o.ev(env).d))
            return E("%s.len()" % o.s, lambda env: len(o.ev(env).a))
        if k == "map":
            t = r.choice([MII, MSI])
            o = self.e_obj(t)
            key = self.key(t, d - 1)
            how = r.choice(["get_or", "get", "get"])
            dflt = self.lit_int()
            if how == "get_or":
                return E("%s.get_or(%s, %d)" % (o.s, key.s, dflt),
                         lambda env: o.ev(env).d.get(key.ev(env), dflt))
            if self.chance(0.5):
                return E("(%s.get(%s) ?? %d)" % (o.s, key.s, dflt),
                         lambda env: o.ev(env).d.get(key.ev(env), dflt))
            return E("%s.get(%s).unwrap_or(%d)" % (o.s, key.s, dflt),
                     lambda env: o.ev(env).d.get(key.ev(env), dflt))
        if k == "idx":
            return self.index_expr(r.choice([VI, VI, VM, BAG]) if self.vars_of(VM) else VI, d)
        if k == "f2i":
            if self.chance(0.7):
                a = self.e_float(d - 1)
                return E("(%s as int)" % a.s, lambda env: f2i(a.ev(env)))
            a = self.e_float32(d - 1)
            return E("(%s as int)" % a.s, lambda env: f2i(a.ev(env)))
        if k == "vecfn":
            o = self.e_obj(VI)
            how = r.choice(["sum", "min", "max", "index_of", "or_insert"])
            if how == "sum":
                return E("%s.sum()" % o.s, lambda env: vec_sum(o.ev(env), 0))
            if how in ("min", "max"):
                dflt = self.lit_int()
                return E("(%s.%s() ?? %d)" % (o.s, how, dflt),
                         lambda env: (lambda x: x[1] if x[0] == "Some" else dflt)(vec_min(o.ev(env), how == "max")))
            if how == "index_of":
                x = self.e_int(d - 1)
                return E("(%s.index_of(%s) ?? -1)" % (o.s, x.s),
                         lambda env: (lambda x: x[1] if x[0] == "Some" else -1)(vec_index_of(o.ev(env), x.ev(env))))
            return E("%s.sum()" % o.s, lambda env: vec_sum(o.ev(env), 0))
        if k == "str":
            s = self.e_str(d - 1)
            how = r.choice(["find", "rfind", "byte"])
            if how == "byte":
                return E("(if %s.len() > 0 { %s[ix(%s, %s.len())] as int } else { -1 })" % (
                    s.s, s.s, (ie := self.e_int(d - 1)).s, s.s),
                    lambda env: (lambda sv: ord(sv[ixm(ie.ev(env), len(sv))]) if sv else -1)(s.ev(env)))
            p = self.pat()
            if how == "find":
                return E("(match %s.find(%s) { Option::Some(sp) => sp.start, Option::None => -1, })" % (s.s, p.s),
                         lambda env: s.ev(env).find(p.ev(env)))
            return E("(match %s.rfind(%s) { Option::Some(sp) => sp.end, Option::None => -1, })" % (s.s, p.s),
                     lambda env: (lambda sv, pv: sv.rfind(pv) + len(pv) if pv in sv else -1)(s.ev(env), p.ev(env)))
        if k == "parse":
            if self.chance(0.5):
                a = self.e_int(d - 1)
                return E('parse_int(format("%%i", %s)).unwrap_or(-99)' % a.s, lambda env: a.ev(env))
            s = self.e_str(d - 1)
            dflt = self.lit_int()
            return E("parse_int(%s).unwrap_or(%d)" % (s.s, dflt),
                     lambda env: (lambda res: res[1] if res[0] == "Ok" else dflt)(parse_int(s.ev(env))))
        if k == "bag":
            o = self.e_obj(BAG)
            return E("%s.n" % o.s, lambda env: o.ev(env).n)
        raise AssertionError(k)

    def index_expr(self, t, d):
        """An int read out of a vector, guarded so it does not panic, or
        rarely not guarded."""
        if t == BAG:
            o = self.e_obj(BAG)
            vs, vev = o.s + ".v", lambda env: o.ev(env).v
        elif t == VM:
            o = self.e_obj(VM)
            key = self.key(MII, d - 1)
            return E("(if %s.len() > 0 { %s[%s.len() - 1].get_or(%s, 0) } else { -2 })" % (o.s, o.s, o.s, key.s),
                     lambda env: (lambda vm: vm.a[-1].d.get(key.ev(env), 0) if vm.a else -2)(o.ev(env)))
        else:
            o = self.e_obj(VI)
            vs, vev = o.s, o.ev
        i = self.e_int(d - 1)
        if self.risky > 0 and self.chance(0.15):
            self.risky -= 1
            return E("%s[%s]" % (vs, i.s), lambda env: vec_index(vev(env), i.ev(env)))
        return E("(if %s.len() > 0 { %s[ix(%s, %s.len())] } else { -1 })" % (vs, vs, i.s, vs),
                 lambda env: (lambda v: v.a[ixm(i.ev(env), len(v.a))] if v.a else -1)(vev(env)))

    def key(self, t, d):
        if t == MII:
            if self.chance(0.7):
                n = self.r.randint(-3, 12)
                return E("(%d)" % n if n < 0 else str(n), lambda env: n)
            return self.e_int(min(d, 1))
        if self.chance(0.7):
            w = self.r.choice(KEYS_S)
            return E('"%s"' % w, lambda env: w)
        if self.chance(0.3):
            f = self.e_float(1)
            return E('format("%%v", %s)' % f.s, lambda env: fmt_float(f.ev(env)))
        return self.e_str(min(d, 1))

    def pat(self):
        w = self.r.choice(PATS)
        return E('"%s"' % w, lambda env: w)

    def e_bool(self, d):
        r = self.r
        ch = [("lit", 1), ("var", 3 if self.vars_of(BOOL) else 0)]
        if d > 0:
            ch += [("icmp", 4), ("fcmp", 3), ("scmp", 3), ("mapc", 3), ("vecc", 2), ("strp", 3), ("not", 1),
                   ("andor", 2), ("veq", 1)]
        k = weighted(r, ch)
        if k == "lit":
            b = self.chance(0.5)
            return E("true" if b else "false", lambda env: b)
        if k == "var":
            name = self.var(BOOL)
            return E(name, lambda env: env[name])
        if k == "not":
            a = self.e_bool(d - 1)
            return E("!%s" % a.s, lambda env: not a.ev(env))
        if k == "andor":
            a, b = self.e_bool(d - 1), self.e_bool(d - 1)
            if self.chance(0.5):
                return E("(%s && %s)" % (a.s, b.s), lambda env: a.ev(env) and b.ev(env))
            return E("(%s || %s)" % (a.s, b.s), lambda env: a.ev(env) or b.ev(env))
        if k in ("icmp", "fcmp", "scmp"):
            t = {"icmp": INT, "fcmp": r.choice([FLT, FLT, F32]), "scmp": STR}[k]
            a, b = self.e(t, d - 1), self.e(t, d - 1)
            op = r.choice(["<", "<=", "==", "!=", ">", ">="])
            f = {"<": lambda x, y: x < y, "<=": lambda x, y: x <= y, "==": lambda x, y: x == y,
                 "!=": lambda x, y: x != y, ">": lambda x, y: x > y, ">=": lambda x, y: x >= y}[op]
            return E("(%s %s %s)" % (a.s, op, b.s), lambda env: f(a.ev(env), b.ev(env)))
        if k == "mapc":
            t = r.choice([MII, MSI])
            o = self.e_obj(t)
            key = self.key(t, d - 1)
            return E("%s.contains(%s)" % (o.s, key.s), lambda env: key.ev(env) in o.ev(env).d)
        if k == "vecc":
            t = r.choice([VI, VS, VF])
            o = self.e_obj(t)
            x = self.e(ELEM[t], d - 1)
            return E("%s.contains(%s)" % (o.s, x.s),
                     lambda env: (lambda v, xv: any(e == xv for e in v.a))(o.ev(env), x.ev(env)))
        if k == "veq":
            t = r.choice([VI, VS, VF])
            a, b = self.e_obj(t), self.e_obj(t)
            return E("(%s == %s)" % (a.s, b.s), lambda env: vec_eq(a.ev(env), b.ev(env)))
        if k == "strp":
            s = self.e_str(d - 1)
            p = self.pat() if self.chance(0.8) else self.e_str(0)
            how = r.choice(["contains", "starts_with", "ends_with"])
            f = {"contains": lambda a, b: b in a, "starts_with": lambda a, b: a.startswith(b),
                 "ends_with": lambda a, b: a.endswith(b)}[how]
            return E("%s.%s(%s)" % (s.s, how, p.s), lambda env: f(s.ev(env), p.ev(env)))
        raise AssertionError(k)

    def flit(self):
        r = self.r
        k = r.random()
        if k < 0.4:
            x = r.choice([0.0, 1.0, -1.0, 0.5, 0.1, 0.2, 0.3, 2.5, -0.0, 1000.0, 3.0, 1e16, 1e-5, 123456.789,
                          0.0001, 9007199254740993.0, 1e21])
        elif k < 0.7:
            x = r.randint(-10000, 10000) / r.choice([1, 2, 4, 8, 10, 100, 1000])
        else:
            x = float(Decimal(r.randint(-99999, 99999)) * Decimal(10) ** r.randint(-8, 8))
        s = format(Decimal(repr(x)), "f")
        if "." not in s:
            s += ".0"
        if s.startswith("-"):
            s = "(" + s + ")"
        return s, float(s.strip("()"))

    def e_float(self, d):
        r = self.r
        ch = [("lit", 3), ("var", 5 if self.vars_of(FLT) else 0)]
        if d > 0:
            ch += [("bin", 6), ("neg", 1), ("i2f", 2), ("f32", 1), ("vec", 2), ("pow", 1)]
        k = weighted(r, ch)
        if k == "lit":
            s, x = self.flit()
            return E(s, lambda env: x)
        if k == "var":
            name = self.var(FLT)
            return E(name, lambda env: env[name])
        if k == "neg":
            a = self.e_float(d - 1)
            return E("(-%s)" % a.s, lambda env: -a.ev(env))
        if k == "i2f":
            a = self.e_int(d - 1)
            return E("(%s as float)" % a.s, lambda env: float(a.ev(env)))
        if k == "f32":
            a = self.e_float32(d - 1)
            return E("(%s as float)" % a.s, lambda env: a.ev(env))
        if k == "pow":
            a = self.e_float(d - 1)
            b = r.choice(["2.0", "3.0", "0.5", "1.0", "0.0", "(-1.0)"])
            bv = float(b.strip("()"))
            return E("(%s ** %s)" % (a.s, b), lambda env: fpow(a.ev(env), bv))
        if k == "vec":
            o = self.e_obj(VF)
            how = r.choice(["sum", "idx", "min"])
            if how == "sum":
                return E("%s.sum()" % o.s, lambda env: vec_sum(o.ev(env), 0.0))
            if how == "min":
                return E("(%s.max() ?? -0.0)" % o.s,
                         lambda env: (lambda x: x[1] if x[0] == "Some" else -0.0)(vec_min(o.ev(env), True)))
            i = self.e_int(d - 1)
            return E("(if %s.len() > 0 { %s[ix(%s, %s.len())] } else { 0.25 })" % (o.s, o.s, i.s, o.s),
                     lambda env: (lambda v: v.a[ixm(i.ev(env), len(v.a))] if v.a else 0.25)(o.ev(env)))
        if k == "bin":
            op = r.choice(["+", "-", "*", "/", "%", "+", "*"])
            a, b = self.e_float(d - 1), self.e_float(d - 1)
            f = {"+": lambda x, y: x + y, "-": lambda x, y: x - y, "*": fmul, "/": fdiv, "%": fmod}[op]
            return E("(%s %s %s)" % (a.s, op, b.s), lambda env: f(a.ev(env), b.ev(env)))
        raise AssertionError(k)

    def e_float32(self, d):
        r = self.r
        ch = [("lit", 3), ("var", 5 if self.vars_of(F32) else 0)]
        if d > 0:
            ch += [("bin", 5), ("conv", 3), ("neg", 1)]
        k = weighted(r, ch)
        if k == "lit":
            x = r.randint(-2000, 2000) / r.choice([1, 2, 4, 8, 16])
            s = repr(float(x))
            return E("(%s as float32)" % s, lambda env: x)
        if k == "var":
            name = self.var(F32)
            return E(name, lambda env: env[name])
        if k == "neg":
            a = self.e_float32(d - 1)
            return E("(-%s)" % a.s, lambda env: -a.ev(env))
        if k == "conv":
            if self.chance(0.7):
                a = self.e_float(d - 1)
                return E("(%s as float32)" % a.s, lambda env: f32(a.ev(env)))
            a = self.e_int(d - 1)
            return E("(%s as float32)" % a.s, lambda env: f32(float(a.ev(env))))
        if k == "bin":
            op = r.choice(["+", "-", "*", "/", "%"])
            a, b = self.e_float32(d - 1), self.e_float32(d - 1)
            f = {"+": lambda x, y: x + y, "-": lambda x, y: x - y, "*": fmul, "/": fdiv, "%": fmod}[op]
            return E("(%s %s %s)" % (a.s, op, b.s), lambda env: f32(f(a.ev(env), b.ev(env))))
        raise AssertionError(k)

    def e_string(self, d):
        return self.e_str(d)

    def e_str(self, d):
        r = self.r
        ch = [("lit", 4), ("var", 5 if self.vars_of(STR) else 0)]
        if d > 0:
            ch += [("cat", 4), ("fmt", 3), ("case", 2), ("trim", 2), ("repl", 2), ("rep", 1), ("pad", 1),
                   ("join", 2), ("idx", 2), ("charat", 1), ("slice", 1), ("ffmt", 2), ("split1", 1)]
        k = weighted(r, ch)
        if k == "lit":
            w = r.choice(WORDS)
            return E('"%s"' % w, lambda env, w=word_val(w): w)
        if k == "var":
            name = self.var(STR)
            return E(name, lambda env: env[name])
        if k == "cat":
            a, b = self.e_str(d - 1), self.e_str(d - 1)
            return E("(%s + %s)" % (a.s, b.s), lambda env: check_size(a.ev(env) + b.ev(env)))
        if k == "fmt":
            a = self.e_int(d - 1)
            if self.chance(0.5):
                return E('format("%%i", %s)' % a.s, lambda env: str(a.ev(env)))
            b = self.e_str(d - 1)
            return E('format("<%%s:%%i>", %s, %s)' % (b.s, a.s), lambda env: "<%s:%d>" % (b.ev(env), a.ev(env)))
        if k == "ffmt":
            if self.chance(0.6):
                a = self.e_float(d - 1)
                how = r.choice(["v", "f", "show"])
                if how == "show":
                    return E("(%s).show()" % a.s, lambda env: fmt_float(a.ev(env)))
                return E('format("%%%s", %s)' % (how, a.s), lambda env: fmt_float(a.ev(env)))
            a = self.e_float32(d - 1)
            return E('format("%%v", %s)' % a.s, lambda env: fmt_float(a.ev(env), True))
        if k == "case":
            a = self.e_str(d - 1)
            if self.chance(0.5):
                return E("%s.to_upper()" % a.s, lambda env: a.ev(env).upper())
            return E("%s.to_lower()" % a.s, lambda env: a.ev(env).lower())
        if k == "trim":
            a = self.e_str(d - 1)
            how = r.choice(["trim", "trim_start", "trim_end"])
            f = {"trim": lambda s: s.strip(" \t\n\r"), "trim_start": lambda s: s.lstrip(" \t\n\r"),
                 "trim_end": lambda s: s.rstrip(" \t\n\r")}[how]
            return E("%s.%s()" % (a.s, how), lambda env: f(a.ev(env)))
        if k == "repl":
            a = self.e_str(d - 1)
            p = self.pat()
            w = self.e_str(0)
            if self.chance(0.5):
                return E("%s.replace_all(%s, %s)" % (a.s, p.s, w.s),
                         lambda env: check_size(a.ev(env).replace(p.ev(env), w.ev(env))))
            return E("%s.replace_first(%s, %s)" % (a.s, p.s, w.s),
                     lambda env: a.ev(env).replace(p.ev(env), w.ev(env), 1))
        if k == "rep":
            a = self.e_str(d - 1)
            n = r.randint(-1, 3)
            return E("%s.repeat(%s)" % (a.s, "(%d)" % n if n < 0 else n), lambda env: check_size(a.ev(env) * max(n, 0)))
        if k == "pad":
            a = self.e_str(d - 1)
            w = r.randint(0, 8)
            fill = r.choice(["*", ".", "ab", "0"])
            if self.chance(0.5):
                return E('%s.pad_left(%d, "%s")' % (a.s, w, fill),
                         lambda env: (lambda s: pad(s, w, fill) + s)(a.ev(env)))
            return E('%s.pad_right(%d, "%s")' % (a.s, w, fill),
                     lambda env: (lambda s: s + pad(s, w, fill))(a.ev(env)))
        if k == "join":
            o = self.e_obj(VS)
            sep = r.choice(["", ",", "-", ", ", "ab"])
            return E('%s.join("%s")' % (o.s, sep), lambda env: check_size(sep.join(o.ev(env).a)))
        if k == "idx":
            o = self.e_obj(VS)
            i = self.e_int(d - 1)
            if self.risky > 0 and self.chance(0.1):
                self.risky -= 1
                return E("%s[%s]" % (o.s, i.s), lambda env: vec_index(o.ev(env), i.ev(env)))
            return E('(if %s.len() > 0 { %s[ix(%s, %s.len())] } else { "?" })' % (o.s, o.s, i.s, o.s),
                     lambda env: (lambda v: v.a[ixm(i.ev(env), len(v.a))] if v.a else "?")(o.ev(env)))
        if k == "charat":
            a = self.e_str(d - 1)
            i = self.e_int(d - 1)
            return E('(%s.char_at(%s) ?? "#")' % (a.s, i.s),
                     lambda env: (lambda s, i: s[i] if 0 <= i < len(s) else "#")(a.ev(env), i.ev(env)))
        if k == "slice":
            a = self.e_str(d - 1)
            i, j = self.e_int(0), self.e_int(0)
            return E('%s.slice(%s, %s).unwrap_or("!")' % (a.s, i.s, j.s),
                     lambda env: slice_clamp(a.ev(env), i.ev(env), j.ev(env)))
        if k == "split1":
            a = self.e_str(d - 1)
            p = self.pat()
            first = self.chance(0.5)
            return E('(match %s.split_once(%s) { Option::Some(pr) => pr[%d], Option::None => "none", })' % (
                a.s, p.s, 0 if first else 1),
                lambda env: (lambda s, pv: s.partition(pv)[0 if first else 2] if pv in s else "none")(
                    a.ev(env), p.ev(env)))
        raise AssertionError(k)

    def e_obj(self, t, copy=False):
        """An expression of an object type: mostly a variable (a place),
        sometimes a fresh value. Never side-effecting. A value to be copied
        (`copy`) never comes from a `mut` borrow: copying one after its
        object was shared leaks it (a filed bug)."""
        r = self.r
        cands = [n for n, fl in self.vars_of(t) if not (copy and "alias" in fl)]
        if t == MSI and self.vars_of(BAG) and self.chance(0.3):
            b = self.var(BAG)
            return E("%s.m" % b, lambda env: env[b].m)
        if t == VI and self.vars_of(BAG) and self.chance(0.2):
            b = self.var(BAG)
            return E("%s.v" % b, lambda env: env[b].v)
        if cands and self.chance(0.85):
            name = r.choice(cands)
            return E(name, lambda env: env[name])
        return self.fresh_obj(t)

    def fresh_obj(self, t, d=1):
        r = self.r
        if t == VI:
            k = r.choice(["sort", "rev", "keys", "vals", "range"] if self.vars_of(VI) or self.vars_of(MII) else ["range"])
            if k in ("sort", "rev") and self.vars_of(VI):
                o = self.e_obj(VI)
                if k == "sort":
                    return E("sort(%s)" % o.s, lambda env: coil_sort(o.ev(env)))
                return E("reverse(%s)" % o.s, lambda env: VecV(o.ev(env).a[::-1]))
            if k in ("keys", "vals") and self.vars_of(MII):
                o = self.e_obj(MII)
                if k == "keys":
                    return E("%s.keys()" % o.s, lambda env: VecV(o.ev(env).d.keys()))
                return E("%s.values()" % o.s, lambda env: VecV(o.ev(env).d.values()))
            a, b = r.randint(-3, 3), r.randint(-1, 6)
            return E("(%s..%d).to_vec()" % ("(%d)" % a if a < 0 else a, b), lambda env: VecV(range(a, b)))
        if t == VS:
            k = r.choice(["split", "split", "sort", "rev", "keys", "chars"])
            if k in ("sort", "rev") and self.vars_of(VS):
                o = self.e_obj(VS)
                if k == "sort":
                    return E("sort(%s)" % o.s, lambda env: coil_sort(o.ev(env)))
                return E("reverse(%s)" % o.s, lambda env: VecV(o.ev(env).a[::-1]))
            if k == "keys" and (self.vars_of(MSI) or self.vars_of(BAG)):
                o = self.e_obj(MSI)
                return E("%s.keys()" % o.s, lambda env: VecV(o.ev(env).d.keys()))
            s = self.e_str(1)
            if k == "chars":
                return E("%s.chars()" % s.s, lambda env: VecV(list(s.ev(env))))
            p = self.pat()
            return E("%s.split(%s)" % (s.s, p.s), lambda env: VecV(s.ev(env).split(p.ev(env))))
        if t == VF:
            if self.vars_of(VF) and self.chance(0.6):
                o = self.e_obj(VF)
                if self.chance(0.5):
                    return E("sort(%s)" % o.s, lambda env: coil_sort(o.ev(env)))
                return E("reverse(%s)" % o.s, lambda env: VecV(o.ev(env).a[::-1]))
            items = [self.e_float(1) for _ in range(r.randint(1, 4))]
            e = self.vec_lit(VF, items)
            return E("Vec::from(%s)" % e.s, e.ev)
        if t == MII or t == MSI:
            if t == MSI and self.vars_of(BAG):
                b = self.var(BAG)
                return E("%s.m" % b, lambda env: env[b].m)
            return E("new_%s()" % t, lambda env: MapV())
        if t == BAG:
            m = self.e_obj(MSI, True)
            v = self.e_obj(VI, True)
            n = self.e_int(1)
            return E("new Bag(%s, %s, %s)" % (m.s, v.s, n.s), lambda env: BagV(cp(m.ev(env)), cp(v.ev(env)), n.ev(env)))
        if t == VM:
            return E("new_vm()", lambda env: VecV([]))
        raise AssertionError(t)

    def vec_lit(self, t, items):
        return E("[%s]" % ", ".join(x.s for x in items), lambda env: VecV([x.ev(env) for x in items]))

    def init_obj(self, t):
        """The right side of a `let` of an object type."""
        r = self.r
        if t in (VI, VS, VF) and (self.chance(0.6) or not self.vars_of(t)):
            items = [self.e(ELEM[t], 1) for _ in range(r.randint(0, 5))]
            return self.vec_lit(t, items)
        if t in (MII, MSI) and self.chance(0.6) or t in (MSS, MIF):
            return E("HashMap::new()", lambda env: MapV())
        return self.e_obj(t, True)

    # -- statements
    def declare(self, name, t, flags=()):
        self.scope.vars.append((name, t, tuple(flags)))

    def s_let(self, t=None):
        r = self.r
        if t is None:
            t = weighted(r, [(INT, 4), (BOOL, 1), (FLT, 3), (F32, 1), (STR, 3), (VI, 2), (VS, 2), (VF, 1),
                             (MII, 3), (MSI, 3), (BAG, 1 if self.vars_of(MSI) else 0), (VM, 1),
                             (MSS, 0.7), (MIF, 0.7)])
        name = self.fresh()
        if t in OBJ:
            e = self.init_obj(t)
            self.declare(name, t)
            return line("let %s: %s = %s;" % (name, TSRC[t], e.s),
                        lambda m, env: env.__setitem__(name, check_size(cp(e.ev(env)))))
        e = self.e(t, 2)
        self.declare(name, t)
        ann = ": %s" % TSRC[t] if t in (F32,) or self.chance(0.3) else ""
        return line("let %s%s = %s;" % (name, ann, e.s), lambda m, env: env.__setitem__(name, check_size(e.ev(env))))

    def s_assign(self):
        r = self.r
        t = r.choice([INT, INT, FLT, STR, STR, F32, VI, VS, MII, BOOL])
        name = self.var(t, "noassign")
        if name is None:
            return self.s_let(t)
        if t in OBJ:
            e = self.e_obj(t, True) if self.chance(0.6) else self.fresh_obj(t)
            return line("%s = %s;" % (name, e.s), lambda m, env: env.__setitem__(name, check_size(cp(e.ev(env)))))
        if t in (INT, STR, FLT) and self.chance(0.5):
            e = self.e(t, 1)
            if t == INT:
                op = r.choice(["+=", "-="])
                f = (lambda a, b: a + b) if op == "+=" else (lambda a, b: a - b)
                return line("%s %s %s;" % (name, op, e.s), lambda m, env: env.__setitem__(name, chk(f(env[name], e.ev(env)))))
            if t == FLT:
                return line("%s += %s;" % (name, e.s), lambda m, env: env.__setitem__(name, env[name] + e.ev(env)))
            return line("%s += %s;" % (name, e.s), lambda m, env: env.__setitem__(name, check_size(env[name] + e.ev(env))))
        e = self.e(t, 2)
        return line("%s = %s;" % (name, e.s), lambda m, env: env.__setitem__(name, check_size(e.ev(env))))

    def s_print(self):
        r = self.r
        t = weighted(r, [(INT, 3), (BOOL, 2), (FLT, 4), (F32, 2), (STR, 4), (VI, 2), (VS, 2), (VF, 2),
                         ("keys", 3), ("opt", 2), ("parse", 1), ("split1", 1)])
        if t in (INT, BOOL, FLT, F32, STR):
            e = self.e(t, 2)
            spec = {INT: "%i", BOOL: "%z", FLT: r.choice(["%v", "%f"]), F32: "%v", STR: "%s"}[t]
            if t == STR and self.chance(0.4):
                return line("out(%s);" % e.s, lambda m, env: m.emit(e.ev(env)))
            return line('out(format("%s", %s));' % (spec, e.s), lambda m, env: m.emit(show(t, e.ev(env))))
        if t in (VI, VS, VF):
            e = self.e_obj(t)
            return line('out(format("%%v", %s));' % e.s, lambda m, env: m.emit(show(t, e.ev(env))))
        if t == "keys":
            mt = r.choice([MII, MSI])
            o = self.e_obj(mt)
            kt = INT if mt == MII else STR
            if self.chance(0.5):
                return line('out(format("%%v %%v", %s.keys(), %s.values()));' % (o.s, o.s),
                            lambda m, env: m.emit("%s %s" % (show(VI if kt == INT else VS, VecV(o.ev(env).d.keys())),
                                                             show(VI, VecV(o.ev(env).d.values())))))
            return line('out(format("%%i %%v", %s.len(), %s.keys()));' % (o.s, o.s),
                        lambda m, env: m.emit("%d %s" % (len(o.ev(env).d),
                                                          show(VI if kt == INT else VS, VecV(o.ev(env).d.keys())))))
        if t == "opt":
            how = r.choice(["get", "pop?", "min", "charat", "find"])
            if how == "get":
                mt = r.choice([MII, MSI])
                o = self.e_obj(mt)
                key = self.key(mt, 1)
                return line('out(format("%%v", %s.get(%s)));' % (o.s, key.s),
                            lambda m, env: m.emit(show(("opt", INT), (lambda d, k: ("Some", d[k]) if k in d else ("None",))(
                                o.ev(env).d, key.ev(env)))))
            if how == "min":
                vt = r.choice([VI, VS, VF])
                o = self.e_obj(vt)
                mx = self.chance(0.5)
                return line('out(format("%%v", %s.%s()));' % (o.s, "max" if mx else "min"),
                            lambda m, env: m.emit(show(("opt", ELEM[vt]), vec_min(o.ev(env), mx))))
            if how == "charat":
                a = self.e_str(1)
                i = self.e_int(1)
                return line('out(format("%%v", %s.char_at(%s)));' % (a.s, i.s),
                            lambda m, env: m.emit(show(("opt", STR), (lambda s, i: ("Some", s[i]) if 0 <= i < len(s)
                                                                      else ("None",))(a.ev(env), i.ev(env)))))
            if how == "find":
                a = self.e_str(1)
                p = self.pat()

                def fev(env):
                    s, pv = a.ev(env), p.ev(env)
                    i = s.find(pv)
                    return "None" if i < 0 else "Some(Span { start: %d, end: %d })" % (i, i + len(pv))
                return line('out(format("%%v", %s.find(%s)));' % (a.s, p.s), lambda m, env: m.emit(fev(env)))
            vt = r.choice([VI, VS, VF])
            o = self.e_obj(vt)
            x = self.e(ELEM[vt], 1)
            return line('out(format("%%v", %s.index_of(%s)));' % (o.s, x.s),
                        lambda m, env: m.emit(show(("opt", INT), vec_index_of(o.ev(env), x.ev(env)))))
        if t == "parse":
            s = self.e_str(1) if self.chance(0.6) else E('"%s"' % (w := r.choice(
                ["12", "-0", "+7", "-", "", "9223372036854775807", "9223372036854775808", "-9223372036854775808",
                 "-9223372036854775809", "00012", "1_000", " 1", "99999999999999999999", "0x10"])), lambda env, w=w: w)
            return line('out(format("%%v", parse_int(%s)));' % s.s,
                        lambda m, env: m.emit(show(("res", INT), parse_int(s.ev(env)))))
        if t == "split1":
            a = self.e_str(1)
            p = self.pat()

            def sev(env):
                s, pv = a.ev(env), p.ev(env)
                if pv not in s:
                    return "None"
                x, _, y = s.partition(pv)
                return "Some((%s, %s))" % (x, y)
            return line('out(format("%%v", %s.split_once(%s)));' % (a.s, p.s), lambda m, env: m.emit(sev(env)))
        raise AssertionError(t)

    def s_map2(self):
        """Maps whose values are not one word or not ints: the paths of
        `insert` / `get` that do not go through `map_put`."""
        r = self.r
        t = r.choice([MSS, MIF])
        name = self.var(t)
        if name is None:
            return self.s_let(t)
        kt, vt = (MSI, STR) if t == MSS else (MII, FLT)
        key = self.key(kt, 1)
        how = weighted(r, [("insert", 5), ("remove", 2), ("get", 2), ("get_or", 2), ("contains", 1), ("iter", 1),
                           ("bulk", 1)])
        if how == "insert":
            v = self.e(vt, 1)

            def run(m, env):
                vv = v.ev(env)
                k = key.ev(env)
                new = k not in env[name].d
                env[name].d[k] = vv
                m.emit(show(BOOL, new))
            return line('out(format("%%z", %s.insert(%s, %s)));' % (name, key.s, v.s), run)
        if how == "remove":
            return line("%s.remove(%s);" % (name, key.s), lambda m, env: env[name].d.pop(key.ev(env), None))
        if how == "get":
            return line('out(format("%%v", %s.get(%s)));' % (name, key.s),
                        lambda m, env: m.emit(show(("opt", vt), (lambda d, k: ("Some", d[k]) if k in d else ("None",))(
                            env[name].d, key.ev(env)))))
        if how == "get_or":
            dflt = self.e(vt, 0)
            spec = "%s" if vt == STR else "%v"
            return line('out(format("%s", %s.get_or(%s, %s)));' % (spec, name, key.s, dflt.s),
                        lambda m, env: m.emit(show(vt, env[name].d.get(key.ev(env), dflt.ev(env)))))
        if how == "contains":
            return line('out(format("%%z", %s.contains(%s)));' % (name, key.s),
                        lambda m, env: m.emit(show(BOOL, key.ev(env) in env[name].d)))
        if how == "bulk":
            n = r.randint(10, 40)
            i = self.fresh("i")
            c = r.randint(2, 9)
            if t == MSS:
                body = 'let _ = %s.insert(format("k%%i", %s %% %d), format("%%i", %s));' % (name, i, c, i)

                def step(env, iv):
                    env[name].d["k%d" % (iv % c)] = str(iv)
            else:
                body = "let _ = %s.insert(%s %% %d, (%s as float) / %d.0);" % (name, i, c, i, c)

                def step(env, iv):
                    env[name].d[iv % c] = iv / c
            rm = 'let _ = %s.remove(%s);' % (name, 'format("k%i", ' + i + ')' if t == MSS else i)

            def run(m, env):
                for iv in range(n):
                    m.tick()
                    step(env, iv)
                for iv in range(n // 2):
                    env[name].d.pop("k%d" % iv if t == MSS else iv, None)
            return S(lambda ind: [ind + "for %s in 0..%d {" % (i, n), ind + "    " + body, ind + "}",
                                  ind + "for %s in 0..%d {" % (i, n // 2), ind + "    " + rm, ind + "}"], run)
        e = self.fresh("e")

        def run(m, env):
            for k, v in list(env[name].d.items()):
                m.tick()
                m.emit("%s=%s" % (show(INT if t == MIF else STR, k), show(vt, v)))
        return S(lambda ind: [ind + "for %s in %s {" % (e, name),
                              ind + '    out(format("%s=%%v", %s.key, %s.value));' % ("%i" if t == MIF else "%s", e, e),
                              ind + "}"], run)

    def s_map(self):
        r = self.r
        t = r.choice([MII, MSI])
        if t == MSI and self.vars_of(BAG) and self.chance(0.3):
            b = self.var(BAG)
            o = E("%s.m" % b, lambda env: env[b].m)
        else:
            mname = self.var(t)
            if mname is None:
                return self.s_let(t)
            o = E(mname, lambda env: env[mname])
        key = self.key(t, 1)
        how = weighted(r, [("insert", 6), ("insert_let", 2), ("remove", 3), ("or_insert", 2), ("and_update", 1),
                           ("and_modify", 2), ("entry", 2), ("clear", 0.3), ("iter", 2)])
        if how == "insert":
            v = self.e_int(1)

            def run(m, env):
                vv = v.ev(env)
                mp = o.ev(env)
                mp.d[key.ev(env)] = vv
                check_size(mp)
            return line("%s.insert(%s, %s);" % (o.s, key.s, v.s), run)
        if how == "insert_let":
            v = self.e_int(1)

            def run(m, env):
                vv = v.ev(env)
                mp = o.ev(env)
                k = key.ev(env)
                new = k not in mp.d
                mp.d[k] = vv
                m.emit(show(BOOL, new))
            return line('out(format("%%z", %s.insert(%s, %s)));' % (o.s, key.s, v.s), run)
        if how == "remove":
            def run(m, env):
                mp = o.ev(env)
                k = key.ev(env)
                had = k in mp.d
                mp.d.pop(k, None)
                if pr:
                    m.emit(show(BOOL, had))
            pr = self.chance(0.4)
            if pr:
                return line('out(format("%%z", %s.remove(%s)));' % (o.s, key.s), run)
            return line("%s.remove(%s);" % (o.s, key.s), run)
        if how == "or_insert":
            v = self.e_int(1)
            name = self.fresh()

            def run(m, env):
                vv = v.ev(env)
                mp = o.ev(env)
                k = key.ev(env)
                if k not in mp.d:
                    mp.d[k] = vv
                env[name] = mp.d[k]
            st = line("let %s = %s.or_insert(%s, %s);" % (name, o.s, key.s, v.s), run)
            self.declare(name, INT)
            return st
        if how == "and_update":
            v = self.e_int(1)

            def run(m, env):
                vv = v.ev(env)
                mp = o.ev(env)
                k = key.ev(env)
                if k in mp.d:
                    mp.d[k] = vv
                m.emit(show(BOOL, k in mp.d))
            return line('out(format("%%z", %s.and_update(%s, %s)));' % (o.s, key.s, v.s), run)
        lam, lev = self.lambda_()
        if how == "and_modify":
            def run(m, env):
                f = lev(env)
                mp = o.ev(env)
                k = key.ev(env)
                if k in mp.d:
                    mp.d[k] = f(mp.d[k])
                    m.emit("true")
                else:
                    m.emit("false")
            return line('out(format("%%z", %s.and_modify(%s, %s)));' % (o.s, key.s, lam), run)
        if how == "entry":
            v = self.e_int(1)
            name = self.fresh()

            def run(m, env):
                f = lev(env)
                vv = v.ev(env)
                mp = o.ev(env)
                k = key.ev(env)
                if k in mp.d:
                    mp.d[k] = f(mp.d[k])
                else:
                    mp.d[k] = vv
                env[name] = mp.d[k]
            st = line("let %s = %s.entry(%s).and_modify(%s).or_insert(%s);" % (name, o.s, key.s, lam, v.s), run)
            self.declare(name, INT)
            return st
        if how == "clear":
            return line("%s.clear();" % o.s, lambda m, env: o.ev(env).d.clear())
        if how == "iter":
            return self.s_for_map(o, t)
        raise AssertionError(how)

    def lambda_(self):
        r = self.r
        op = r.choice(["+", "-", "*"])
        cv = self.var(INT)
        if cv and self.chance(0.5):
            return "fn (int n) use (%s) => n %s %s" % (cv, op, cv), lambda env: Lam(op, env[cv])
        c = r.randint(-3, 5)
        return "fn (int n) => n %s %s" % (op, "(%d)" % c if c < 0 else c), lambda env: Lam(op, c)

    def s_for_map(self, o, t):
        e = self.fresh("e")
        self.push()
        self.loop += 1
        old_for = self.in_for
        self.in_for = True
        # e is a Pair: e.key / e.value as ints or strings.
        kt = INT if t == MII else STR
        kname, vname = self.fresh("k"), self.fresh("x")
        self.declare(kname, kt, ("noassign",))
        self.declare(vname, INT, ("noassign",))
        body = [line("let %s = %s.key;" % (kname, e), lambda m, env: env.__setitem__(kname, env[e][0])),
                line("let %s = %s.value;" % (vname, e), lambda m, env: env.__setitem__(vname, env[e][1]))]
        body += self.stmts(self.r.randint(1, 3))
        self.in_for = old_for
        self.loop -= 1
        self.pop()

        def run(m, env):
            snap = list(o.ev(env).d.items())
            for kv in snap:
                m.tick()
                env[e] = kv
                try:
                    run_body(m, env, body)
                except BreakSignal:
                    break
                except ContinueSignal:
                    continue
        return S(lambda ind: block_lines("for %s in %s" % (e, o.s), body, ind), run)

    def s_vec(self):
        r = self.r
        t = r.choice([VI, VI, VS, VF, VM, "bagv"])
        if t == "bagv":
            b = self.var(BAG)
            if b is None:
                return self.s_let(BAG) if self.vars_of(MSI) else self.s_let(VI)
            t = VI
            o = E("%s.v" % b, lambda env: env[b].v)
            assignable = True
        else:
            name = self.var(t)
            if name is None:
                return self.s_let(t)
            o = E(name, lambda env: env[name])
            # A parameter or a borrowed name is changed, never replaced.
            assignable = name in [n for n, _ in self.vars_of(t, "noassign")]
        if t == VM:
            return self.s_vm(o)
        et = ELEM[t]
        how = weighted(r, [("push", 6), ("pop", 2), ("insert", 3), ("remove", 2), ("set", 3),
                           ("sort", 2 if assignable else 0),
                           ("clear", 0.3), ("for", 3), ("insert_bad", 0.3 if self.risky else 0)])
        if how == "push":
            x = self.e(et, 1)

            def run(m, env):
                xv = x.ev(env)
                check_size(o.ev(env)).a.append(xv)
            return line("%s.push(%s);" % (o.s, x.s), run)
        if how == "pop":
            def run(m, env):
                v = o.ev(env)
                m.emit(show(("opt", et), ("Some", v.a.pop()) if v.a else ("None",)))
            return line('out(format("%%v", %s.pop()));' % o.s, run)
        if how in ("insert", "insert_bad"):
            x = self.e(et, 1)
            i = self.e_int(1)
            if how == "insert_bad":
                self.risky -= 1

                def run(m, env):
                    xv = x.ev(env)
                    iv = i.ev(env)
                    v = o.ev(env)
                    if iv < 0 or iv > len(v.a):
                        raise Panic("Vec::insert: index %d out of bounds (len %d)" % (iv, len(v.a)))
                    v.a.insert(iv, xv)
                return line("%s.insert(%s, %s);" % (o.s, i.s, x.s), run)

            def run(m, env):
                xv = x.ev(env)
                v = o.ev(env)
                iv = ixm(i.ev(env), len(v.a) + 1)
                v.a.insert(iv, xv)
                check_size(v)
            return line("%s.insert(ix(%s, %s.len() + 1), %s);" % (o.s, i.s, o.s, x.s), run)
        if how == "remove":
            i = self.e_int(1)

            def run(m, env):
                iv = i.ev(env)
                v = o.ev(env)
                m.emit(show(("opt", et), ("Some", v.a.pop(iv)) if 0 <= iv < len(v.a) else ("None",)))
            return line('out(format("%%v", %s.remove(%s)));' % (o.s, i.s), run)
        if how == "set":
            x = self.e(et, 1)
            i = self.e_int(1)
            if self.risky > 0 and self.chance(0.2):
                self.risky -= 1

                def run(m, env):
                    xv = x.ev(env)
                    iv = i.ev(env)
                    v = o.ev(env)
                    if iv < 0 or iv >= len(v.a):
                        raise Panic("index out of bounds")
                    v.a[iv] = xv
                return line("%s[%s] = %s;" % (o.s, i.s, x.s), run)

            def run(m, env):
                v = o.ev(env)
                if v.a:
                    xv = x.ev(env)
                    v.a[ixm(i.ev(env), len(v.a))] = xv
            return S(lambda ind: [ind + "if %s.len() > 0 {" % o.s,
                                  ind + "    %s[ix(%s, %s.len())] = %s;" % (o.s, i.s, o.s, x.s), ind + "}"], run)
        if how == "sort":
            if self.chance(0.6):
                return line("%s = sort(%s);" % (o.s, o.s), lambda m, env: setattr(o.ev(env), "a", coil_sort(o.ev(env)).a))
            return line("%s = reverse(%s);" % (o.s, o.s), lambda m, env: setattr(o.ev(env), "a", o.ev(env).a[::-1]))
        if how == "clear":
            return line("%s.clear();" % o.s, lambda m, env: o.ev(env).a.clear())
        if how == "for":
            return self.s_for_vec(o, t)
        raise AssertionError(how)

    def s_vm(self, o):
        r = self.r
        how = r.choice(["push", "push", "ins", "for", "set"])
        if how == "push":
            m_ = self.e_obj(MII, True)
            return line("%s.push(%s);" % (o.s, m_.s),
                        lambda m, env: check_size(o.ev(env)).a.append(cp(m_.ev(env))))
        if how == "ins":
            i = self.e_int(1)
            key = self.key(MII, 1)
            v = self.e_int(1)

            def run(m, env):
                vm = o.ev(env)
                if vm.a:
                    vv = v.ev(env)
                    mp = vm.a[ixm(i.ev(env), len(vm.a))]
                    mp.d[key.ev(env)] = vv
            return S(lambda ind: [ind + "if %s.len() > 0 {" % o.s,
                                  ind + "    %s[ix(%s, %s.len())].insert(%s, %s);" % (o.s, i.s, o.s, key.s, v.s),
                                  ind + "}"], run)
        if how == "set":
            i = self.e_int(1)
            m_ = self.e_obj(MII, True)

            def run(m, env):
                vm = o.ev(env)
                if vm.a:
                    nv = cp(m_.ev(env))
                    vm.a[ixm(i.ev(env), len(vm.a))] = nv
            return S(lambda ind: [ind + "if %s.len() > 0 {" % o.s,
                                  ind + "    %s[ix(%s, %s.len())] = %s;" % (o.s, i.s, o.s, m_.s), ind + "}"], run)
        return self.s_for_vec(o, VM)

    def s_for_vec(self, o, t):
        x = self.fresh("x")
        self.push()
        self.declare(x, ELEM[t], ("noassign",))
        self.loop += 1
        old = self.in_for
        self.in_for = True
        body = self.stmts(self.r.randint(1, 3))
        self.in_for = old
        self.loop -= 1
        self.pop()

        def run(m, env):
            for item in [cp(e) for e in o.ev(env).a]:
                m.tick()
                env[x] = item
                try:
                    run_body(m, env, body)
                except BreakSignal:
                    break
                except ContinueSignal:
                    continue
        return S(lambda ind: block_lines("for %s in %s" % (x, o.s), body, ind), run)

    def s_share(self):
        """`let c = mut a`, `for mut m in vm`, and a lambda that captures a
        map or vector by value."""
        r = self.r
        k = r.choice(["mut", "formut", "lam", "lam"])
        if k == "mut":
            t = r.choice([MII, MSI, VI, VS])
            a = self.var(t, "noassign")
            if a is None:
                return self.s_let(t)
            c = self.fresh()
            # Neither name is copied from while the borrow lives (copying
            # the borrowed object and then using the borrow leaks it: a
            # filed bug); `a` is not replaced under the borrow (E0149).
            mark_noassign(self.scope, a, "alias")
            self.declare(c, t, ("noassign", "alias"))
            return line("let %s = mut %s;" % (c, a), lambda m, env: env.__setitem__(c, env[a]))
        if k == "formut":
            o = self.var(VM)
            if o is None:
                return self.s_let(VM)
            x = self.fresh("mm")
            key = self.key(MII, 1)
            v = self.e_int(1)
            body = "%s.insert(%s, %s);" % (x, key.s, v.s)

            def run(m, env):
                for mm in env[o].a:
                    m.tick()
                    env[x] = mm
                    vv = v.ev(env)
                    mm.d[key.ev(env)] = vv
            return S(lambda ind: [ind + "for mut %s in %s {" % (x, o), ind + "    " + body, ind + "}"], run)
        t = r.choice([MII, MSI, VI])
        o = self.var(t, "alias")
        if o is None:
            return self.s_let(t)
        name = self.fresh("g")
        c = r.randint(-3, 9)
        if t == MII:
            src = "fn (int n) use (%s) => %s.get_or(n, %s) + n" % (o, o, ilit(c))

            def mk(snap):
                return lambda n: chk(snap.d.get(n, c) + n)
        elif t == MSI:
            src = 'fn (int n) use (%s) => %s.get_or(format("k%%i", n), %s) + %s.len()' % (o, o, ilit(c), o)

            def mk(snap):
                return lambda n: chk(snap.d.get("k%d" % n, c) + len(snap.d))
        else:
            src = "fn (int n) use (%s) => %s.len() * n + %s" % (o, o, ilit(c))

            def mk(snap):
                return lambda n: chk(len(snap.a) * n + c)
        self.declare(name, LAM, ("noassign",))
        return line("let %s = %s;" % (name, src), lambda m, env: env.__setitem__(name, mk(cp(env[o]))))

    def s_bulk(self):
        """Many entries at once: map growth and compaction, sorts that merge."""
        r = self.r
        i = self.fresh("i")
        n = r.randint(10, 60)
        a, b, c = r.choice([1, 2, 3, -1, 7]), r.randint(-5, 5), r.randint(1, 9)
        bs = "(%d)" % b if b < 0 else str(b)
        t = r.choice([MII, MII, MSI, VI, VS, VF])
        name = self.var(t)
        if name is None:
            return self.s_let(t)
        if t == MII:
            if self.chance(0.6):
                body = "%s.insert(%s * %s + %s, %s + %d);" % (name, i, ilit(a), bs, i, c)

                def step(env, iv):
                    env[name].d[iv * a + b] = iv + c
            else:
                body = "%s.remove(%s * %s + %s);" % (name, i, ilit(a), bs)

                def step(env, iv):
                    env[name].d.pop(iv * a + b, None)
        elif t == MSI:
            if self.chance(0.6):
                body = 'let _ = %s.insert(format("k%%i", %s %% %d), %s);' % (name, i, c + 3, i)

                def step(env, iv):
                    env[name].d["k%d" % (iv % (c + 3))] = iv
            else:
                body = 'let _ = %s.remove(format("k%%i", %s * %s));' % (name, i, ilit(a))

                def step(env, iv):
                    env[name].d.pop("k%d" % (iv * a), None)
        elif t == VI:
            body = "%s.push((%s * %s + %s) %% %d);" % (name, i, ilit(a * 7), bs, c + 5)

            def step(env, iv):
                x = iv * a * 7 + b
                env[name].a.append(-(abs(x) % (c + 5)) if x < 0 else x % (c + 5))
        elif t == VS:
            body = '%s.push(format("s%%i", (%s * %s) %% %d));' % (name, i, ilit(a * 3), c + 4)

            def step(env, iv):
                x = iv * a * 3
                env[name].a.append("s%d" % (-(abs(x) % (c + 4)) if x < 0 else x % (c + 4)))
        else:
            body = "%s.push((%s as float) / %d.0 - %s);" % (name, i, c, "(%d.0)" % b if b < 0 else "%d.0" % b)

            def step(env, iv):
                env[name].a.append(fdiv(float(iv), float(c)) - float(b))
        tail = []
        if t in (VI, VS, VF) and self.chance(0.7) and name in [n for n, _ in self.vars_of(t, "noassign")]:
            tail.append("%s = sort(%s);" % (name, name))
        lines = ["for %s in 0..%d {" % (i, n), "    " + body, "}"] + tail

        def run(m, env):
            for iv in range(n):
                m.tick()
                step(env, iv)
            check_size(env[name])
            if tail:
                env[name].a = coil_sort(env[name]).a
        return S(lambda ind: [ind + ln for ln in lines], run)

    def s_bag(self):
        r = self.r
        b = self.var(BAG)
        if b is None:
            return self.s_let(BAG) if self.vars_of(MSI) else self.s_let(MSI)
        how = r.choice(["add", "n", "copy", "copy"])
        if how == "add":
            k = self.key(MSI, 1)
            x = self.e_int(1)

            def run(m, env):
                kv, xv = k.ev(env), x.ev(env)
                bg = env[b]
                bg.m.d[kv] = xv
                bg.v.a.append(xv)
                bg.n = chk(bg.n + xv)
                m.emit(str(bg.n))
            return line('out(format("%%i", %s.add(%s, %s)));' % (b, k.s, x.s), run)
        if how == "n":
            x = self.e_int(1)
            return line("%s.n += %s;" % (b, x.s),
                        lambda m, env: setattr(env[b], "n", chk(env[b].n + x.ev(env))))
        c = self.fresh()
        self.declare(c, BAG)
        return line("let %s = %s;" % (c, b), lambda m, env: env.__setitem__(c, cp(env[b])))

    def s_call(self):
        if not self.fns:
            return self.s_let()
        f = self.r.choice(self.fns)
        args, used = [], set()
        for pn, pt in f.params:
            if pt in OBJ:
                cands = [n for n, _ in self.vars_of(pt) if n not in used]
                if cands and self.chance(0.85):
                    n = self.r.choice(cands)
                    used.add(n)
                    args.append(E(n, lambda env, n=n: env[n]))
                else:
                    args.append(self.fresh_obj(pt))
            else:
                args.append(self.e(pt, 1))
        # An argument built from the object another argument passes in
        # (`f(x, new Bag(m, x, 1))`) sees the callee's writes to it, which it
        # should not: a filed compiler bug, kept out of the programs.
        refs = [a.s for a, (_, pt) in zip(args, f.params) if pt in OBJ and re.fullmatch(r"[a-z]\w*", a.s)]
        for j, (a, (_, pt)) in enumerate(zip(args, f.params)):
            if any(a.s != n and re.search(r"\b%s\b" % n, a.s) for n in refs):
                args[j] = E("new_%s()" % pt, lambda env: MapV()) if pt in (MII, MSI) else self.e(pt, 0) \
                    if pt not in OBJ else E("new Bag(new_msi(), [], 0)", lambda env: BagV(MapV(), VecV([]), 0)) \
                    if pt == BAG else E("new_vm()" if pt == VM else "Vec::new()", lambda env: VecV([]))
        name = self.fresh()
        self.declare(name, f.ret)

        def run(m, env):
            vals = [a.ev(env) for a in args]
            env[name] = cp(f.call(m, vals))
        return line("let %s = %s(%s);" % (name, f.name, ", ".join(a.s for a in args)), run)

    def s_if(self):
        c = self.e_bool(2)
        self.push()
        a = self.stmts(self.r.randint(1, 3))
        self.pop()
        b = []
        if self.chance(0.4):
            self.push()
            b = self.stmts(self.r.randint(1, 2))
            self.pop()

        def run(m, env):
            run_body(m, env, a if c.ev(env) else b)

        def lines(ind):
            out = block_lines("if %s" % c.s, a, ind, "}" if not b else "} else {")
            if b:
                for st in b:
                    out += st.lines(ind + "    ")
                out.append(ind + "}")
            return out
        return S(lines, run)

    def s_for_range(self):
        i = self.fresh("i")
        lo = self.r.randint(-2, 2)
        hi = lo + self.r.randint(0, 5)
        self.push()
        self.declare(i, INT, ("noassign",))
        self.loop += 1
        old = self.in_for
        self.in_for = True
        body = self.stmts(self.r.randint(1, 4))
        self.in_for = old
        self.loop -= 1
        self.pop()

        def run(m, env):
            for iv in range(lo, hi):
                m.tick()
                env[i] = iv
                try:
                    run_body(m, env, body)
                except BreakSignal:
                    break
                except ContinueSignal:
                    continue
        los = "(%d)" % lo if lo < 0 else str(lo)
        return S(lambda ind: block_lines("for %s in %s..%d" % (i, los, hi), body, ind), run)

    def s_jump(self):
        c = self.e_bool(1)
        brk = not self.in_for or self.chance(0.5)
        kw = "break" if brk else "continue"
        sig = BreakSignal if brk else ContinueSignal

        def run(m, env):
            if c.ev(env):
                raise sig()
        return S(lambda ind: [ind + "if %s {" % c.s, ind + "    %s;" % kw, ind + "}"], run)

    def push(self):
        self.scope = Scope(self.scope)

    def pop(self):
        self.scope = self.scope.parent

    def stmt(self):
        r = self.r
        self.budget -= 1
        deep = self.budget > 0 and self.depth < 2
        ch = [("let", 5), ("assign", 4), ("print", 6), ("map", 7), ("map2", 2), ("vec", 6), ("bag", 1.5),
              ("bulk", 1.5),
              ("share", 1.5),
              ("call", 2 if self.fns else 0), ("if", 2 if deep else 0), ("for", 2 if deep else 0),
              ("jump", 1 if self.loop else 0)]
        k = weighted(r, ch)
        if k in ("if", "for"):
            self.depth += 1
            try:
                return self.s_if() if k == "if" else self.s_for_range()
            finally:
                self.depth -= 1
        return getattr(self, "s_" + k)()

    def stmts(self, n):
        out = []
        for _ in range(n):
            if self.budget <= 0:
                break
            out.append(self.stmt())
        return out

    def function(self, idx):
        r = self.r
        params = []
        for _ in range(r.randint(1, 3)):
            pt = r.choice([VI, MII, MSI, BAG, STR, INT, VS, VF, FLT])
            if pt == BAG and not any(p[1] == MSI for p in params):
                pt = MSI
            params.append((self.fresh("p"), pt))
        ret = r.choice([INT, STR, BOOL, FLT])
        saved = self.scope
        self.scope = Scope()
        for n, t in params:
            self.declare(n, t, ("noassign",))
        self.budget = r.randint(2, 6)
        self.depth = 0
        body = self.stmts(self.budget)
        ret_e = self.e(ret, 2)
        self.scope = saved
        return Fn("f%d" % idx, params, ret, body, ret_e)

    def program(self):
        r = self.r
        self.risky = 1 if self.chance(0.4) else 0
        for i in range(r.randint(0, 3)):
            self.fns.append(self.function(i))
        self.scope = Scope()
        self.depth = 0
        self.budget = int(r.randint(25, 45) * self.size)
        main = []
        # A few values of each kind to work on.
        for t in [MII, MSI, VI] + r.sample([VS, VF, STR, FLT, INT, F32], 3):
            main.append(self.s_let(t))
        main += self.stmts(self.budget)
        # Everything main still holds, so a wrong value anywhere shows.
        for name, t, _ in self.scope.vars:
            main.append(self.s_dump(name, t))
        return Program(self.fns, main)

    def s_dump(self, name, t):
        if t in (MSS, MIF):
            kt, vt = (VS, VS) if t == MSS else (VI, VF)
            return line('out(format("%s %%v %%v", %s.keys(), %s.values()));' % (name, name, name),
                        lambda m, env: m.emit("%s %s %s" % (name, show(kt, VecV(env[name].d.keys())),
                                                            show(vt, VecV(env[name].d.values())))))
        if t in (MII, MSI):
            kt = VI if t == MII else VS
            return line('out(format("%s %%v %%v", %s.keys(), %s.values()));' % (name, name, name),
                        lambda m, env: m.emit("%s %s %s" % (name, show(kt, VecV(env[name].d.keys())),
                                                            show(VI, VecV(env[name].d.values())))))
        if t == BAG:
            return line('out(format("%s %%v %%v %%v %%i", %s.m.keys(), %s.m.values(), %s.v, %s.n));' % (
                name, name, name, name, name),
                lambda m, env: m.emit("%s %s %s %s %d" % (name, show(VS, VecV(env[name].m.d.keys())),
                                                         show(VI, VecV(env[name].m.d.values())),
                                                         show(VI, env[name].v), env[name].n)))
        if t == VM:
            return line('for mm in %s {\n        out(format("%s %%v %%v", mm.keys(), mm.values()));\n    }' % (
                name, name),
                lambda m, env: [m.emit("%s %s %s" % (name, show(VI, VecV(mm.d.keys())), show(VI, VecV(mm.d.values()))))
                                for mm in env[name].a])
        if t == LAM:
            return line('out(format("%s %%i %%i", %s(1), %s(-2)));' % (name, name, name),
                        lambda m, env: m.emit("%s %d %d" % (name, env[name](1), env[name](-2))))
        spec = {INT: "%i", BOOL: "%z", STR: "[%s]"}.get(t, "%v")
        return line('out(format("%s %s", %s));' % (name, spec, name),
                    lambda m, env: m.emit("%s %s" % (name, "[%s]" % env[name] if t == STR else show(t, env[name]))))


def generate(seed, size=1.0, fuel=60000):
    """A program whose model run finishes within `fuel`: (Program, expect)."""
    sub = 0
    while True:
        g = Gen(seed * 1000 + sub, size)
        p = g.program()
        exp = p.expect(fuel)
        if exp is not None:
            return p, exp
        sub += 1


# ---------------------------------------------------------------- the library

# Copied from coil-stdlib 0181c4a (doc comments dropped): collections::map,
# the text traits (case maps ASCII only), collections::{sort, reverse},
# conv::parse_int and the collections::vec traits, then the program's own
# helpers. The model above follows this code.
LIB = r'''use io::{stdout, write};
use string::{format, to_bytes, from_bytes, slice_bytes};
use key_index::{eq_mode as ki_eq_mode, word_mode as ki_word_mode, map_table, map_find, map_put, map_probe, map_add, map_live, map_len, map_remove, map_compact, map_clear};

const INT_MIN = 0 - 9223372036854775807 - 1;

fn out(string s) {
    let _ = write(stdout(), to_bytes(s + "\n"));
}

fn ix(int i, int n) -> int {
    return (i % n + n) % n;
}

fn is_digit(byte c) -> bool {
    return c >= "0" && c <= "9";
}
fn is_space(byte c) -> bool {
    return c == " " || c == "\t" || c == "\n" || c == "\r";
}

fn digit_val(byte c) -> Option<int> {
    if !is_digit(c) {
        return Option::None;
    }
    return Option::Some((c as int) - (("0" as byte) as int));
}

fn hex_val(byte c) -> Option<int> {
    if is_digit(c) {
        return digit_val(c);
    }
    if c >= "a" && c <= "f" {
        return Option::Some((c as int) - (("a" as byte) as int) + 10);
    }
    if c >= "A" && c <= "F" {
        return Option::Some((c as int) - (("A" as byte) as int) + 10);
    }
    return Option::None;
}

fn sub(string s, int start, int end) -> Result<string, string> {
    return match slice_bytes(s, start, end) {
        Result::Ok(x) => x,
        Result::Err(_) => raise "utf8",
    };
}

fn max_int(int a, int b) -> int {
    if a > b {
        return a;
    }
    return b;
}

fn space_at(string s, int i) -> bool {
    return is_space(s[i]);
}

fn match_at(string s, string needle, int at) -> bool {
    let m = needle.len();
    if at < 0 || at > s.len() - m {
        return false;
    }
    let j = 0;
    while j < m && s[at + j] == needle[j] {
        j = j + 1;
    }
    return j == m;
}

fn find_at(string hay, string needle, int from) -> int {
    let n = hay.len();
    let m = needle.len();
    let i = from;
    if i < 0 {
        i = 0;
    }
    if i > n {
        i = n;
    }
    if m == 0 {
        return i;
    }
    let last = n - m;
    let first = needle[0];
    if m == 1 {
        while i <= last {
            if hay[i] == first {
                return i;
            }
            i = i + 1;
        }
        return -1;
    }
    let k = m - 1;
    let tail = needle[k];
    while i <= last {
        if hay[i] == first && hay[i + k] == tail {
            let j = 1;
            while j < k && hay[i + j] == needle[j] {
                j = j + 1;
            }
            if j >= k {
                return i;
            }
        }
        i = i + 1;
    }
    return -1;
}

fn rfind_at(string hay, string needle) -> int {
    let m = needle.len();
    let i = hay.len() - m;
    if m == 0 {
        return i;
    }
    let first = needle[0];
    let k = m - 1;
    let tail = needle[k];
    while i >= 0 {
        if hay[i] == first && hay[i + k] == tail {
            let j = 1;
            while j < k && hay[i + j] == needle[j] {
                j = j + 1;
            }
            if j >= k {
                return i;
            }
        }
        i = i - 1;
    }
    return -1;
}

#[inline(always)]
fn ascii_piece(string s, int start, int end) -> string {
    return match slice_bytes(s, start, end) {
        Result::Ok(x) => x,
        Result::Err(_) => "",
    };
}

fn shift_ascii(string s, byte from_lo, byte from_hi, int delta) -> string {
    let n = s.len();
    let i = 0;
    while i < n && (s[i] < from_lo || s[i] > from_hi) {
        i = i + 1;
    }
    if i >= n {
        return s;
    }
    let out: Vec<byte> = Vec::with_capacity(n);
    let j = 0;
    while j < i {
        out.push(s[j]);
        j = j + 1;
    }
    while i < n {
        let c = s[i];
        if c >= from_lo && c <= from_hi {
            out.push(((c as int) + delta) as byte);
        } else {
            out.push(c);
        }
        i = i + 1;
    }
    return match from_bytes(out) {
        Result::Ok(x) => x,
        Result::Err(_) => panic "text: case mapping broke UTF-8",
    };
}

fn is_ascii(string s) -> bool {
    let i = 0;
    while i < s.len() {
        if s[i] as int >= 128 {
            return false;
        }
        i = i + 1;
    }
    return true;
}

fn padding(string s, int width, string fill) -> string {
    let out = "";
    if fill.len() == 0 {
        return out;
    }
    while s.len() + out.len() < width {
        out = out + fill;
    }
    return out;
}

fn next_char(string s, int i) -> int {
    let n = s.len();
    let j = i + 1;
    while j < n && s[j] as int >= 128 && s[j] as int < 192 {
        j = j + 1;
    }
    return j;
}

fn span_text(string s, int start, int end) -> string {
    if start <= 0 && end >= s.len() {
        return s;
    }
    return match slice_bytes(s, start, end) {
        Result::Ok(x) => x,
        Result::Err(_) => panic "text: pattern span splits a character",
    };
}

#[derive(Show, Eq)]
class Span {
    pub start: int,
    pub end: int,
}

trait Pattern<P> {
    fn find_in(P pat, string hay, int from) -> Option<Span> {}

    fn is_prefix_of(P pat, string hay) -> bool {}

    fn is_suffix_of(P pat, string hay) -> bool {}

    fn split_of(P pat, string hay) -> Vec<string> {
        return split_by_find(pat, hay);
    }

    fn expand(P pat, string template) -> string {
        return template;
    }
}

fn split_by_find<P: Pattern>(P pat, string s) -> Vec<string> {
    let out: Vec<string> = Vec::new();
    let piece = 0;
    let from = 0;
    while from <= s.len() {
        let span = pat.find_in(s, from) ?? new Span(-1, -1);
        if span.start < 0 {
            break;
        }
        let start = span.start;
        let end = span.end;
        out.push(span_text(s, piece, start));
        piece = end;
        from = end;
        if end == start {
            from = next_char(s, end);
        }
    }
    out.push(span_text(s, piece, s.len()));
    return out;
}

fn split_byte(string s, byte b) -> Vec<string> {
    let n = s.len();
    let out: Vec<string> = Vec::new();
    let piece = 0;
    while true {
        let i = piece;
        while i < n && s[i] != b {
            i = i + 1;
        }
        let text = match slice_bytes(s, piece, i) {
            Result::Ok(x) => x,
            Result::Err(_) => "",
        };
        out.push(text);
        if i >= n {
            return out;
        }
        piece = i + 1;
    }
}

impl Pattern for string {
    pub fn find_in(string pat, string hay, int from) -> Option<Span> {
        let at = find_at(hay, pat, from);
        if at < 0 {
            return Option::None;
        }
        return Option::Some(new Span(at, at + pat.len()));
    }

    pub fn is_prefix_of(string pat, string hay) -> bool {
        return match_at(hay, pat, 0);
    }

    pub fn is_suffix_of(string pat, string hay) -> bool {
        return match_at(hay, pat, hay.len() - pat.len());
    }

    pub fn expand(string pat, string template) -> string {
        return template;
    }

    pub fn split_of(string pat, string hay) -> Vec<string> {
        if pat.len() == 1 {
            return split_byte(hay, pat[0]);
        }
        return split_by_find(pat, hay);
    }
}

trait Searchable<T: Show> {
    fn contains<P: Pattern>(T hay, P pat) -> bool {
        return pat.find_in(hay.show(), 0).is_some();
    }

    fn starts_with<P: Pattern>(T hay, P pat) -> bool {
        return pat.is_prefix_of(hay.show());
    }

    fn ends_with<P: Pattern>(T hay, P pat) -> bool {
        return pat.is_suffix_of(hay.show());
    }

    fn find<P: Pattern>(T hay, P pat) -> Option<Span> {
        return pat.find_in(hay.show(), 0);
    }

    fn find_all<P: Pattern>(T hay, P pat) -> Vec<Span> {
        let s = hay.show();
        let out: Vec<Span> = Vec::new();
        let from = 0;
        while from <= s.len() {
            let span = pat.find_in(s, from) ?? new Span(-1, -1);
            if span.start < 0 {
                break;
            }
            let start = span.start;
            let end = span.end;
            out.push(span);
            from = end;
            if end == start {
                from = next_char(s, end);
            }
        }
        return out;
    }

    fn split<P: Pattern>(T hay, P pat) -> Vec<string> {
        return pat.split_of(hay.show());
    }

    fn split_once<P: Pattern>(T hay, P pat) -> Option<(string, string)> {
        let s = hay.show();
        let span = match pat.find_in(s, 0) {
            Option::Some(found) => found,
            Option::None => {
                return Option::None;
            },
        };
        return Option::Some((span_text(s, 0, span.start), span_text(s, span.end, s.len())));
    }

    fn replace_first<P: Pattern>(T hay, P pat, string with) -> string {
        let s = hay.show();
        let span = match pat.find_in(s, 0) {
            Option::Some(found) => found,
            Option::None => {
                return s;
            },
        };
        return span_text(s, 0, span.start) + pat.expand(with) + span_text(s, span.end, s.len());
    }

    fn replace_all<P: Pattern>(T hay, P pat, string with) -> string {
        let s = hay.show();
        let out = "";
        let piece = 0;
        let from = 0;
        while from <= s.len() {
            let span = pat.find_in(s, from) ?? new Span(-1, -1);
            if span.start < 0 {
                break;
            }
            let start = span.start;
            let end = span.end;
            out = out + span_text(s, piece, start) + pat.expand(with);
            piece = end;
            from = end;
            if end == start {
                from = next_char(s, end);
            }
        }
        return out + span_text(s, piece, s.len());
    }
}

impl Searchable for string {
}

trait Joined<V> {
    fn join(V parts, string sep) -> string {}
}

impl Joined for Vec<string> {
    pub fn join(Vec<string> parts, string sep) -> string
        ensures parts.len() > 0 || result == ""
        ensures parts.len() != 1 || result == parts[0]
    {
        if parts.len() == 0 {
            return "";
        }
        let out = parts[0];
        let i = 1;
        while i < parts.len() {
            out = out + sep + parts[i];
            i = i + 1;
        }
        return out;
    }
}

fn parse_int_radix(string s, int radix) -> Result<int, string> {
    if radix != 10 && radix != 16 {
        raise "invalid radix";
    }
    let n = s.len();
    let i = 0;
    let negative = false;
    if n > 0 {
        let c = s[0];
        if c == "-" || c == "+" {
            negative = c == "-";
            i = 1;
        }
    }
    if i >= n {
        raise "invalid integer";
    }
    let value = 0;
    let failed = 0;
    if radix == 10 && n - i <= 18 {
        while i < n {
            let digit = (s[i] as int) - 48;
            if digit < 0 || digit > 9 {
                failed = 1;
                break;
            }
            value = value * 10 - digit;
            i = i + 1;
        }
    } else {
        while i < n {
            let digit = if radix == 10 {
                digit_val(s[i]) ?? -1
            } else {
                hex_val(s[i]) ?? -1
            };
            if digit < 0 {
                failed = 1;
                break;
            }
            if value < (INT_MIN + digit) / radix {
                failed = 2;
                break;
            }
            value = value * radix - digit;
            i = i + 1;
        }
    }
    if failed == 1 {
        raise "invalid integer";
    }
    if failed == 2 {
        raise "overflow";
    }
    if negative {
        return value;
    }
    if value == INT_MIN {
        raise "overflow";
    }
    return 0 - value;
}

fn parse_int(string s) -> Result<int, string> {
    return parse_int_radix(s, 10)?;
}

fn sort_run() -> int {
    return 24;
}

fn insertion_range<T: Ord>(Vec<T> buf, int lo, int hi) -> int {
    let i = lo + 1;
    while i < hi {
        let x = buf[i];
        let j = i;
        while j > lo && x < buf[j - 1] {
            buf[j] = buf[j - 1];
            j = j - 1;
        }
        buf[j] = x;
        i = i + 1;
    }
    return 0;
}

fn merge_into<T: Ord>(Vec<T> src, Vec<T> dst, int lo, int mid, int hi) -> int {
    let k = lo;
    if mid >= hi || !(src[mid] < src[mid - 1]) {
        while k < hi {
            dst[k] = src[k];
            k = k + 1;
        }
        return 0;
    }
    let a = lo;
    let b = mid;
    while a < mid && b < hi {
        if src[b] < src[a] {
            dst[k] = src[b];
            b = b + 1;
        } else {
            dst[k] = src[a];
            a = a + 1;
        }
        k = k + 1;
    }
    while a < mid {
        dst[k] = src[a];
        a = a + 1;
        k = k + 1;
    }
    while b < hi {
        dst[k] = src[b];
        b = b + 1;
        k = k + 1;
    }
    return 0;
}

fn min_int(int a, int b) -> int
    ensures result <= a && result <= b
    ensures result == a || result == b
{
    if a < b {
        return a;
    }
    return b;
}

fn sort<T: Ord>(Vec<T> arr) -> Vec<T>
    ensures result.len() == arr.len()
{
    let n = arr.len();
    let a: Vec<T> = Vec::with_capacity(n);
    let b: Vec<T> = Vec::with_capacity(n);
    let i = 0;
    while i < n {
        a.push(arr[i]);
        b.push(arr[i]);
        i = i + 1;
    }
    let run = sort_run();
    let lo = 0;
    while lo < n {
        let hi = min_int(lo + run, n);
        insertion_range(a, lo, hi);
        lo = hi;
    }
    let in_a = true;
    let width = run;
    while width < n {
        let pos = 0;
        while pos < n {
            let mid = min_int(pos + width, n);
            let hi = min_int(pos + width + width, n);
            if in_a {
                merge_into(a, b, pos, mid, hi);
            } else {
                merge_into(b, a, pos, mid, hi);
            }
            pos = hi;
        }
        in_a = !in_a;
        width = width + width;
    }
    if in_a {
        return a;
    }
    return b;
}

fn reverse<T>(Vec<T> arr) -> Vec<T>
    ensures result.len() == arr.len()
{
    let n = arr.len();
    let out: Vec<T> = Vec::new();
    let i = n;
    while i > 0 {
        i = i - 1;
        out.push(arr[i]);
    }
    return out;
}

class Pair<K, V> {
    pub key: K,
    pub value: V,
}

class HashMap<K, V> {

    pub ix: Vec<int>,
    pub keys: Vec<K>,
    pub vals: Vec<V>,
}

view class Entry<K, V> {
    mut map: HashMap<K, V>,
    key: K,
    slot: int,
}

class HashMapIter<K, V> {
    map: HashMap<K, V>,
    slot: int,
}

impl HashMap<K, V> {
    pub static fn with_capacity(int cap) -> HashMap<K, V> {
        let keys: Vec<K> = Vec::with_capacity(cap);
        let vals: Vec<V> = Vec::with_capacity(cap);
        return new HashMap(map_table(cap), keys, vals);
    }

    pub static fn new() -> HashMap<K, V> {
        return HashMap::with_capacity(0);
    }

    pub fn len() -> int {
        return map_len(self.ix);
    }

    pub fn is_empty() -> bool {
        return map_len(self.ix) == 0;
    }

    pub fn capacity() -> int {
        return (self.ix[0] + 1) / 2;
    }

    pub fn clear()
        ensures self.keys.len() == 0 && self.vals.len() == 0
    {
        map_clear(self.ix);
        self.keys.clear();
        self.vals.clear();
    }

    pub fn keys() -> Vec<K>
        ensures result.len() <= self.keys.len()
    {
        let out: Vec<K> = Vec::with_capacity(map_len(self.ix));
        let i = 0;
        while i < self.keys.len() {
            if map_live(self.ix, i) {
                out.push(self.keys[i]);
            }
            i = i + 1;
        }
        return out;
    }

    pub fn values() -> Vec<V>
        ensures result.len() <= self.keys.len()
    {
        let out: Vec<V> = Vec::with_capacity(map_len(self.ix));
        let i = 0;
        while i < self.vals.len() {
            if map_live(self.ix, i) {
                out.push(self.vals[i]);
            }
            i = i + 1;
        }
        return out;
    }

    pub fn iter() -> HashMapIter<K, V> {
        return new HashMapIter(self, 0);
    }
}

impl HashMap<K: Eq + Hash, V> {
    fn find(K k) -> int {
        return self.find_hashed(k, k.hash());
    }

    fn find_hashed(K k, int h) -> int {
        let mode = ki_eq_mode(k);
        if mode > 0 {
            return map_find(self.ix, self.keys, h, k, mode);
        }
        return self.probe_eq(k, h);
    }

    fn probe_eq(K k, int h) -> int {
        let s = map_probe(self.ix, h, -1);
        while s >= 0 && self.keys[s] != k {
            s = map_probe(self.ix, h, s);
        }
        return s;
    }

    fn push_hashed(K k, int h, V v) {
        let _ = map_add(self.ix, h);
        self.keys.push(k);
        self.vals.push(v);
    }

    pub fn insert(K k, V v) -> bool {
        let h = k.hash();
        let mode = ki_eq_mode(k);
        let vmode = ki_word_mode(v);
        if mode > 0 && vmode > 0 {
            return map_put(self, h, k, v, mode, vmode, 1) < 0;
        }
        let s = self.find_hashed(k, h);
        if s >= 0 {
            self.vals[s] = v;
            return false;
        }
        self.push_hashed(k, h, v);
        return true;
    }

    pub fn or_insert(K k, V v) -> V {
        let h = k.hash();
        let mode = ki_eq_mode(k);
        let vmode = ki_word_mode(v);
        if mode > 0 && vmode > 0 {
            let r = map_put(self, h, k, v, mode, vmode, 0);
            if r >= 0 {
                return self.vals[r];
            }
            return v;
        }
        let s = self.find_hashed(k, h);
        if s >= 0 {
            return self.vals[s];
        }
        self.push_hashed(k, h, v);
        return v;
    }

    pub fn or_insert_with(K k, () -> V make) -> V {
        let h = k.hash();
        let s = self.find_hashed(k, h);
        if s >= 0 {
            return self.vals[s];
        }
        let v = make();
        self.push_hashed(k, h, v);
        return v;
    }

    pub fn and_update(K k, V v) -> bool {
        let s = self.find(k);
        if s >= 0 {
            self.vals[s] = v;
            return true;
        }
        return false;
    }

    pub fn and_modify(K k, V -> V f) -> bool {
        let s = self.find(k);
        if s >= 0 {
            self.vals[s] = f(self.vals[s]);
            return true;
        }
        return false;
    }

    pub fn entry(K k) -> Entry<K, V> {
        return new Entry(mut self, k, self.find(k));
    }

    pub fn contains(K k) -> bool {
        return self.find(k) >= 0;
    }

    pub fn get_or(K k, V fallback) -> V {
        let s = self.find(k);
        if s >= 0 {
            return self.vals[s];
        }
        return fallback;
    }

    pub fn get(K k) -> Option<V> {
        let s = self.find(k);
        if s >= 0 {
            return Some(self.vals[s]);
        }
        return None;
    }

    pub fn remove(K k) -> bool {
        let s = self.find(k);
        if s < 0 || !map_remove(self.ix, s) {
            return false;
        }
        let n = map_len(self.ix);
        let dead = self.keys.len() - n;
        if dead > 8 && dead > n {
            let keys: Vec<K> = Vec::with_capacity(n);
            let vals: Vec<V> = Vec::with_capacity(n);
            let i = 0;
            while i < self.keys.len() {
                if map_live(self.ix, i) {
                    keys.push(self.keys[i]);
                    vals.push(self.vals[i]);
                }
                i = i + 1;
            }
            self.keys = keys;
            self.vals = vals;
            let _ = map_compact(self.ix);
        }
        return true;
    }
}

impl Entry<K: Eq + Hash, V> {
    pub fn key() -> K {
        return self.key;
    }

    pub fn exists() -> bool {
        return self.slot >= 0;
    }

    pub fn get_or(V fallback) -> V {
        if self.slot >= 0 {
            return self.map.vals[self.slot];
        }
        return fallback;
    }

    pub fn or_insert(V v) -> V {
        if self.slot >= 0 {
            return self.map.vals[self.slot];
        }
        self.map.insert(self.key, v);
        return v;
    }

    pub fn or_insert_with(() -> V make) -> V {
        if self.slot >= 0 {
            return self.map.vals[self.slot];
        }
        let v = make();
        self.map.insert(self.key, v);
        return v;
    }

    pub fn and_update(V v) -> Entry<K, V> {
        if self.slot >= 0 {
            self.map.vals[self.slot] = v;
        }
        return self;
    }

    pub fn and_modify(V -> V f) -> Entry<K, V> {
        if self.slot >= 0 {
            self.map.vals[self.slot] = f(self.map.vals[self.slot]);
        }
        return self;
    }
}

impl HashMapIter<K, V> {
    pub fn next() -> Option<Pair<K, V>> {
        let n = self.map.vals.len();
        while self.slot < n {
            let s = self.slot;
            self.slot = self.slot + 1;
            if map_live(self.map.ix, s) {
                return Option::Some(new Pair(self.map.keys[s], self.map.vals[s]));
            }
        }
        return Option::None;
    }
}

impl IntoIterator for HashMap<K, V> {
    type Item = Pair<K, V>;
    type IntoIter = HashMapIter<K, V>;
    pub fn into_iter(HashMap<K, V> m) -> HashMapIter<K, V> {
        return m.iter();
    }
}

impl Iterator for HashMapIter<K, V> {
    type Item = Pair<K, V>;
    pub fn next(HashMapIter<K, V> it) -> Option<Pair<K, V>> {
        return it.next();
    }
}

trait VecEq<V> {
    type Item;

    fn contains(V xs, Item needle) -> bool {}

    fn index_of(V xs, Item needle) -> Option<int> {}

    fn dedup(V xs) -> Vec<Item> {}
}

impl VecEq for Vec<T: Eq> {
    type Item = T;

    pub fn contains(Vec<T> xs, T needle) -> bool
        ensures !result || xs.len() > 0
    {
        let i = 0;
        while i < xs.len() {
            if xs[i] == needle {
                return true;
            }
            i = i + 1;
        }
        return false;
    }

    pub fn index_of(Vec<T> xs, T needle) -> Option<int> {
        let i = 0;
        while i < xs.len() {
            if xs[i] == needle {
                return Option::Some(i);
            }
            i = i + 1;
        }
        return Option::None;
    }

    pub fn dedup(Vec<T> xs) -> Vec<T>
        ensures result.len() <= xs.len()
        ensures xs.len() == 0 || result.len() > 0
    {
        let out: Vec<T> = Vec::new();
        let i = 0;
        while i < xs.len() {
            if i == 0 || xs[i] != xs[i - 1] {
                out.push(xs[i]);
            }
            i = i + 1;
        }
        return out;
    }
}

trait VecOrd<V> {
    type Item;

    fn min(V xs) -> Option<Item> {}

    fn max(V xs) -> Option<Item> {}

    fn binary_search(V xs, Item needle) -> Option<int> {}
}

impl VecOrd for Vec<T: Ord> {
    type Item = T;

    pub fn min(Vec<T> xs) -> Option<T> {
        if xs.len() == 0 {
            return Option::None;
        }
        let best = xs[0];
        let i = 1;
        while i < xs.len() {
            if xs[i] < best {
                best = xs[i];
            }
            i = i + 1;
        }
        return Option::Some(best);
    }

    pub fn max(Vec<T> xs) -> Option<T> {
        if xs.len() == 0 {
            return Option::None;
        }
        let best = xs[0];
        let i = 1;
        while i < xs.len() {
            if xs[i] > best {
                best = xs[i];
            }
            i = i + 1;
        }
        return Option::Some(best);
    }

    pub fn binary_search(Vec<T> xs, T needle) -> Option<int> {
        let lo = 0;
        let hi = xs.len();
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if xs[mid] < needle {
                lo = mid + 1;
            } else {
                if needle < xs[mid] {
                    hi = mid;
                } else {
                    return Option::Some(mid);
                }
            }
        }
        return Option::None;
    }
}

trait VecSum<V> {
    type Item;

    fn sum(V xs) -> Item {}
}

impl VecSum for Vec<int> {
    type Item = int;

    pub fn sum(Vec<int> xs) -> int {
        let total = 0;
        let i = 0;
        while i < xs.len() {
            total = total + xs[i];
            i = i + 1;
        }
        return total;
    }
}

impl VecSum for Vec<float> {
    type Item = float;

    pub fn sum(Vec<float> xs) -> float {
        let total = 0.0;
        let i = 0;
        while i < xs.len() {
            total = total + xs[i];
            i = i + 1;
        }
        return total;
    }
}
trait Text<T> {
    fn trim(T s) -> string {}
    fn trim_start(T s) -> string {}
    fn trim_end(T s) -> string {}
    fn to_lower(T s) -> string {}
    fn to_upper(T s) -> string {}
    fn chars(T s) -> Vec<string> {}
    fn char_len(T s) -> int {}
    fn char_at(T s, int i) -> Option<string> {}
    fn pad_left(T s, int width, string fill) -> string {}
    fn pad_right(T s, int width, string fill) -> string {}
    fn repeat(T s, int n) -> string {}
    fn slice(T s, int start, int end) -> Result<string, string> {}
    fn split_at(T s, int at) -> Result<(string, string), string> {}
    fn rfind(T s, string needle) -> Option<Span> {}
}
fn span_start(Option<Span> r) -> int {
    return match r {
        Option::Some(span) => span.start,
        Option::None => -1,
    };
}
impl Text for string {
    pub fn trim(string s) -> string
        ensures result.len() <= s.len()
    {
        let lo = 0;
        let hi = s.len();
        while lo < hi && space_at(s, lo) {
            lo = lo + 1;
        }
        while hi > lo && space_at(s, hi - 1) {
            hi = hi - 1;
        }
        return ascii_piece(s, lo, hi);
    }

    pub fn trim_start(string s) -> string
        ensures result.len() <= s.len()
    {
        let lo = 0;
        while lo < s.len() && space_at(s, lo) {
            lo = lo + 1;
        }
        return ascii_piece(s, lo, s.len());
    }

    pub fn trim_end(string s) -> string
        ensures result.len() <= s.len()
    {
        let hi = s.len();
        while hi > 0 && space_at(s, hi - 1) {
            hi = hi - 1;
        }
        return ascii_piece(s, 0, hi);
    }

    pub fn to_lower(string s) -> string {
        if is_ascii(s) {
            return shift_ascii(s, "A", "Z", 32);
        }
        return s;
    }

    pub fn to_upper(string s) -> string {
        if is_ascii(s) {
            return shift_ascii(s, "a", "z", -32);
        }
        return s;
    }

    pub fn chars(string s) -> Vec<string>
        ensures result.len() <= s.len()
    {
        let out: Vec<string> = Vec::new();
        let i = 0;
        while i < s.len() {
            let next = next_char(s, i);
            out.push(span_text(s, i, next));
            i = next;
        }
        return out;
    }


    pub fn char_len(string s) -> int
        ensures result >= 0 && result <= s.len()
    {
        let n = 0;
        let i = 0;
        while i < s.len() {
            // Continuation bytes are `10xxxxxx`; every other byte starts a character.
            let b = s[i] as int;
            if b < 128 || b >= 192 {
                n = n + 1;
            }
            i = i + 1;
        }
        return n;
    }

    pub fn char_at(string s, int i) -> Option<string> {
        if i < 0 {
            return Option::None;
        }
        let at = 0;
        let k = 0;
        while at < s.len() {
            let next = next_char(s, at);
            if k == i {
                return Option::Some(span_text(s, at, next));
            }
            k = k + 1;
            at = next;
        }
        return Option::None;
    }

    pub fn pad_left(string s, int width, string fill) -> string
        ensures fill.len() != 1 || result.len() == max_int(width, s.len())
        ensures fill.len() != 0 || result == s
    {
        return padding(s, width, fill) + s;
    }

    pub fn pad_right(string s, int width, string fill) -> string
        ensures fill.len() != 1 || result.len() == max_int(width, s.len())
        ensures fill.len() != 0 || result == s
    {
        return s + padding(s, width, fill);
    }


    pub fn repeat(string s, int n) -> string
        ensures n > 0 || result == ""
        ensures n <= 0 || result.len() == s.len() * n
    {
        let out = "";
        let i = 0;
        while i < n {
            out = out + s;
            i = i + 1;
        }
        return out;
    }

    pub fn slice(string s, int start, int end) -> Result<string, string> {
        return sub(s, start, end)?;
    }

    pub fn split_at(string s, int at) -> Result<(string, string), string> {
        if at < 0 {
            at = 0;
        }
        if at > s.len() {
            at = s.len();
        }
        let left = sub(s, 0, at)?;
        let right = sub(s, at, s.len())?;
        return (left, right);
    }

    pub fn rfind(string s, string needle) -> Option<Span>
        ensures span_start(result) < 0 || match_at(s, needle, span_start(result))
    {
        let at = rfind_at(s, needle);
        if at < 0 {
            return Option::None;
        }
        return Option::Some(new Span(at, at + needle.len()));
    }
}

fn new_mii() -> HashMap<int, int> {
    return HashMap::new();
}

fn new_msi() -> HashMap<string, int> {
    return HashMap::new();
}

fn new_vm() -> Vec<HashMap<int, int>> {
    return [];
}

class Bag {
    pub m: HashMap<string, int>,
    pub v: Vec<int>,
    pub n: int,
}

impl Bag {
    pub fn add(string k, int x) -> int {
        self.m.insert(k, x);
        self.v.push(x);
        self.n += x;
        return self.n;
    }

    pub fn total() -> int {
        return self.n + self.v.len() + self.m.len();
    }
}
'''


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--seed", type=int, default=0)
    ap.add_argument("--size", type=float, default=1.0)
    ap.add_argument("--expect", action="store_true", help="print the model's stdout and panic after the source")
    a = ap.parse_args()
    p, (out, panic) = generate(a.seed, a.size)
    sys.stdout.write(p.src())
    if a.expect:
        print("// ---- expected stdout")
        for ln in out:
            print("// " + ln)
        print("// ---- panic: %s" % panic)


if __name__ == "__main__":
    main()
