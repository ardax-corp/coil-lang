#!/usr/bin/env python3
"""Random Coil program generator with a reference model.

Each program is built as a small AST. The AST prints as Coil source and also
runs on a Python model of the language, which gives the expected stdout and
whether (and why) the program panics. `fuzz.py` compiles the source with every
engine and option it is asked for and compares each run with the model.

Only behaviour the language documents is modelled: 64-bit `int` that traps on
overflow, `/` toward zero, `%` with the dividend's sign, shift counts in
0..=63, copy-on-write values (`let b = a` gives `b` its own value), argument
passing that lets a callee change the caller's object, `use (…)` captures by
value, `for x in v` walking the value `v` had when the loop began, `mut`
borrows, `Option`, `Result` with `raise` / `?`, payload enums, classes with
methods, tuples and first-class function values.

    python3 scripts/fuzz/gen.py --seed 7            # print a program
    python3 scripts/fuzz/gen.py --seed 7 --expect   # and what it prints
"""

import argparse
import random
import sys

INT_MIN = -(1 << 63)
INT_MAX = (1 << 63) - 1


class Panic(Exception):
    def __init__(self, kind):
        super().__init__(kind)
        self.kind = kind


class OutOfFuel(Exception):
    pass


class Unmodelled(Exception):
    """The program does something the model does not pin down (an element
    written while its index expression's right side changes the vector)."""


class ReturnSignal(Exception):
    def __init__(self, value):
        super().__init__()
        self.value = value


class BreakSignal(Exception):
    pass


class ContinueSignal(Exception):
    pass


def chk(x):
    if x < INT_MIN or x > INT_MAX:
        raise Panic("integer overflow")
    return x


def wrap64(x):
    x &= (1 << 64) - 1
    return x - (1 << 64) if x >> 63 else x


def tdiv(a, b):
    if b == 0:
        raise Panic("division by zero")
    q = abs(a) // abs(b)
    if (a < 0) != (b < 0):
        q = -q
    return chk(q)


def trem(a, b):
    if b == 0:
        raise Panic("division by zero")
    r = abs(a) % abs(b)
    return -r if a < 0 else r


def shift_count(n):
    if n < 0 or n > 63:
        raise Panic("shift count out of range")
    return n


def ipow(b, e):
    if e < 0:
        raise Panic("negative exponent")
    r = 1
    for _ in range(e):
        r = chk(r * b)
        if r == 0 or r == 1 and b == 1:
            break
    if b == -1:
        r = -1 if e % 2 else 1
    return r


# ---------------------------------------------------------------- values


class VecV:
    __slots__ = ("items",)

    def __init__(self, items):
        self.items = list(items)

    def copy(self):
        return VecV([x.copy() if isinstance(x, VecV) else x for x in self.items])

    def __eq__(self, o):
        return isinstance(o, VecV) and self.items == o.items

    def show(self):
        return "[" + ", ".join(x.show() if isinstance(x, VecV) else str(x) for x in self.items) + "]"


class ObjV:
    """An instance of the generated class `P { a: int, b: int, v: Vec<int> }`."""

    __slots__ = ("a", "b", "v")

    def __init__(self, a, b, v):
        self.a, self.b, self.v = a, b, v

    def copy(self):
        return ObjV(self.a, self.b, self.v.copy())

    def __eq__(self, o):
        return isinstance(o, ObjV) and (self.a, self.b, self.v) == (o.a, o.b, o.v)


class Closure:
    __slots__ = ("params", "body", "env")

    def __init__(self, params, body, env):
        self.params, self.body, self.env = params, body, env


def copy_val(v):
    if isinstance(v, (VecV, ObjV)):
        return v.copy()
    return v


def show_opt(o):
    return "None" if o[0] == "N" else "Some(%d)" % o[1]


# ---------------------------------------------------------------- runtime


class Cell:
    __slots__ = ("v",)

    def __init__(self, v):
        self.v = v


class Env:
    def __init__(self, parent=None):
        self.vars = {}
        self.parent = parent

    def lookup(self, name):
        e = self
        while e is not None:
            if name in e.vars:
                return e.vars[name]
            e = e.parent
        raise KeyError(name)

    def define(self, name, cell):
        self.vars[name] = cell


class Machine:
    def __init__(self, prog, fuel):
        self.prog = prog
        self.fuel = fuel
        self.out = []

    def tick(self, n=1):
        self.fuel -= n
        if self.fuel < 0:
            raise OutOfFuel()


# ---------------------------------------------------------------- types
# 'int' 'bool' 'vec' 'P' 'opt' 'sh' 'tup' 'res' ('fn', n): n int params -> int

INT, BOOL, VEC, OBJ, OPT, SH, TUP, RES = "int", "bool", "vec", "P", "opt", "sh", "tup", "res"
STR, VV = "str", "vv"
OBJECT_TYPES = (VEC, OBJ, VV)


def tsrc(t):
    if isinstance(t, tuple):
        if t[1] == 1:
            return "int -> int"
        return "fn(" + ", ".join(["int"] * t[1]) + ") -> int"
    return {
        INT: "int",
        BOOL: "bool",
        VEC: "Vec<int>",
        OBJ: "P",
        OPT: "Option<int>",
        SH: "Sh",
        TUP: "(int, int)",
        RES: "Result<int, string>",
        STR: "string",
        VV: "Vec<Vec<int>>",
    }[t]


# ---------------------------------------------------------------- expressions


class Expr:
    prec = 100  # atoms

    def wrap(self, prec):
        s = self.src()
        return s if self.prec > prec else "(" + s + ")"


class Lit(Expr):
    def __init__(self, v):
        self.v = v
        if isinstance(v, bool):
            self.prec = 100
        elif v < 0:
            self.prec = 0  # always parenthesise a negative literal

    def src(self):
        if isinstance(self.v, bool):
            return "true" if self.v else "false"
        if self.v == INT_MIN:
            return "(-9223372036854775807 - 1)"
        return str(self.v)

    def ev(self, m, env):
        return self.v


class Var(Expr):
    def __init__(self, name):
        self.name = name

    def src(self):
        return self.name

    def ev(self, m, env):
        return env.lookup(self.name).v


BINOPS = {
    "*": 9, "/": 9, "%": 9,
    "+": 8, "-": 8,
    "<<": 7, ">>": 7,
    "&": 6, "^": 5, "|": 4,
    "==": 3, "!=": 3, "<": 3, "<=": 3, ">": 3, ">=": 3,
    "&&": 2, "||": 1,
}


class Bin(Expr):
    def __init__(self, op, a, b):
        self.op, self.a, self.b = op, a, b
        self.prec = BINOPS[op]

    def src(self):
        # Parenthesise every operand that is not an atom: the fuzzer is not
        # testing precedence tables, and comparisons do not chain.
        return "%s %s %s" % (self.a.wrap(99), self.op, self.b.wrap(99))

    def ev(self, m, env):
        m.tick()
        op = self.op
        if op == "&&":
            return self.a.ev(m, env) and self.b.ev(m, env)
        if op == "||":
            return self.a.ev(m, env) or self.b.ev(m, env)
        return apply(op, self.a.ev(m, env), self.b.ev(m, env))


def apply(op, a, b):
    if op == "+":
        return chk(a + b)
    if op == "-":
        return chk(a - b)
    if op == "*":
        return chk(a * b)
    if op == "/":
        return tdiv(a, b)
    if op == "%":
        return trem(a, b)
    if op == "&":
        return a & b
    if op == "|":
        return a | b
    if op == "^":
        return a ^ b
    if op == "<<":
        return wrap64(a << shift_count(b))
    if op == ">>":
        return a >> shift_count(b)
    if op == "==":
        return a == b
    if op == "!=":
        return a != b
    if op == "<":
        return a < b
    if op == "<=":
        return a <= b
    if op == ">":
        return a > b
    if op == ">=":
        return a >= b
    raise AssertionError(op)


class Pow(Expr):
    prec = 10

    def __init__(self, a, e):
        self.a, self.e = a, e

    def src(self):
        return "%s ** %s" % (self.a.wrap(99), self.e.wrap(99))

    def ev(self, m, env):
        m.tick()
        a = self.a.ev(m, env)
        e = self.e.ev(m, env)
        m.tick(max(0, min(e, 64)))
        return ipow(a, e)


class Un(Expr):
    prec = 11

    def __init__(self, op, a):
        self.op, self.a = op, a

    def src(self):
        return self.op + self.a.wrap(99)

    def ev(self, m, env):
        m.tick()
        a = self.a.ev(m, env)
        if self.op == "-":
            return chk(-a)
        if self.op == "~":
            return ~a
        return not a


class IfE(Expr):
    prec = 0

    def __init__(self, c, a, b):
        self.c, self.a, self.b = c, a, b

    def src(self):
        # A branch that is itself an `if` goes in parentheses: unwrapped, a
        # `match` in its branch fails to parse (coil-lang#3591).
        def br(e):
            return "(" + e.src() + ")" if isinstance(e, IfE) else e.src()

        return "if %s { %s } else { %s }" % (self.c.src(), br(self.a), br(self.b))

    def ev(self, m, env):
        m.tick()
        return self.a.ev(m, env) if self.c.ev(m, env) else self.b.ev(m, env)


class CastByte(Expr):
    """`(e as byte) as int`: the low 8 bits."""

    def __init__(self, a):
        self.a = a

    def src(self):
        return "(%s as byte) as int" % self.a.wrap(99)

    prec = 0

    def ev(self, m, env):
        return self.a.ev(m, env) & 255


class BoolInt(Expr):
    prec = 0

    def __init__(self, a):
        self.a = a

    def src(self):
        return "%s as int" % self.a.wrap(99)

    def ev(self, m, env):
        return 1 if self.a.ev(m, env) else 0


class FmtLen(Expr):
    """`format("%i", e).len()`: digits plus sign."""

    def __init__(self, a):
        self.a = a

    def src(self):
        return 'format("%%i", %s).len()' % self.a.src()

    def ev(self, m, env):
        m.tick()
        return len(str(self.a.ev(m, env)))


class Len(Expr):
    def __init__(self, a):
        self.a = a

    def src(self):
        return "%s.len()" % self.a.wrap(99)

    def ev(self, m, env):
        # The length of a literal array is its item count, known at
        # compile time: its items are not evaluated (like `typeof`).
        if isinstance(self.a, VecLit) and self.a.items:
            return len(self.a.items)
        v = self.a.ev(m, env)
        return len(v) if isinstance(v, str) else len(v.items)


class Index(Expr):
    def __init__(self, a, i):
        self.a, self.i = a, i

    def src(self):
        return "%s[%s]" % (self.a.wrap(99), self.i.src())

    def ev(self, m, env):
        m.tick()
        v = self.a.ev(m, env).items
        i = self.i.ev(m, env)
        if i < 0 or i >= len(v):
            raise Panic("index out of bounds")
        return v[i]


class Field(Expr):
    def __init__(self, a, f):
        self.a, self.f = a, f

    def src(self):
        return "%s.%s" % (self.a.wrap(99), self.f)

    def ev(self, m, env):
        return getattr(self.a.ev(m, env), self.f)


class TupIdx(Expr):
    def __init__(self, a, k):
        self.a, self.k = a, k

    def src(self):
        return "%s[%d]" % (self.a.wrap(99), self.k)

    def ev(self, m, env):
        return self.a.ev(m, env)[self.k]


class TupLit(Expr):
    def __init__(self, a, b):
        self.a, self.b = a, b

    def src(self):
        return "(%s, %s)" % (self.a.src(), self.b.src())

    def ev(self, m, env):
        return (self.a.ev(m, env), self.b.ev(m, env))


class VecLit(Expr):
    def __init__(self, items):
        self.items = items

    def src(self):
        if not self.items:
            return "Vec::new()"
        return "[" + ", ".join(e.src() for e in self.items) + "]"

    def ev(self, m, env):
        m.tick(len(self.items) + 1)
        return VecV([e.ev(m, env) for e in self.items])


class NewP(Expr):
    prec = 0

    def __init__(self, a, b, v):
        self.a, self.b, self.v = a, b, v

    def src(self):
        return "new P(%s, %s, %s)" % (self.a.src(), self.b.src(), self.v.src())

    def ev(self, m, env):
        m.tick()
        a = self.a.ev(m, env)
        b = self.b.ev(m, env)
        v = copy_val(self.v.ev(m, env))
        return ObjV(a, b, v)


class SomeE(Expr):
    def __init__(self, a):
        self.a = a

    def src(self):
        return "Option::Some(%s)" % self.a.src()

    def ev(self, m, env):
        return ("S", self.a.ev(m, env))


class NoneE(Expr):
    """`Option::None` where the expected type says `Option<int>`, else the
    prelude's `none()`: a bare `Option::None` in `format("%v", …)` has no type."""

    bare = False

    def src(self):
        return "Option::None" if self.bare else "none()"

    def ev(self, m, env):
        return ("N",)


class ShE(Expr):
    def __init__(self, case, args):
        self.case, self.args = case, args

    def src(self):
        if not self.args:
            return "Sh::" + self.case
        return "Sh::%s(%s)" % (self.case, ", ".join(a.src() for a in self.args))

    def ev(self, m, env):
        return (self.case,) + tuple(a.ev(m, env) for a in self.args)


class OkE(Expr):
    def __init__(self, a):
        self.a = a

    def src(self):
        return "Result::Ok(%s)" % self.a.src()

    def ev(self, m, env):
        return ("Ok", self.a.ev(m, env))


class UnwrapOr(Expr):
    def __init__(self, a, d):
        self.a, self.d = a, d

    def src(self):
        return "%s.unwrap_or(%s)" % (self.a.wrap(99), self.d.src())

    def ev(self, m, env):
        m.tick()
        o = self.a.ev(m, env)
        d = self.d.ev(m, env)
        if o[0] in ("S", "Ok"):
            return o[1]
        return d


class Coalesce(Expr):
    """`o ?? d`: `d` runs only when `o` is `None`."""

    prec = 0

    def __init__(self, a, d):
        self.a, self.d = a, d

    def src(self):
        return "%s ?? %s" % (self.a.wrap(99), self.d.wrap(99))

    def ev(self, m, env):
        o = self.a.ev(m, env)
        return o[1] if o[0] == "S" else self.d.ev(m, env)


class IsSome(Expr):
    def __init__(self, a):
        self.a = a

    def src(self):
        return "%s.is_some()" % self.a.wrap(99)

    def ev(self, m, env):
        return self.a.ev(m, env)[0] == "S"


class MatchOpt(Expr):
    prec = 0

    def __init__(self, a, name, some, none):
        self.a, self.name, self.some, self.none = a, name, some, none

    def src(self):
        return "match %s { Option::Some(%s) => %s, Option::None => %s }" % (
            self.a.src(), self.name, self.some.src(), self.none.src())

    def ev(self, m, env):
        m.tick()
        o = self.a.ev(m, env)
        if o[0] == "S":
            e = Env(env)
            e.define(self.name, Cell(o[1]))
            return self.some.ev(m, e)
        return self.none.ev(m, env)


class MatchRes(Expr):
    prec = 0

    def __init__(self, a, name, ok, err):
        self.a, self.name, self.ok, self.err = a, name, ok, err

    def src(self):
        return "match %s { Result::Ok(%s) => %s, Result::Err(_) => %s }" % (
            self.a.src(), self.name, self.ok.src(), self.err.src())

    def ev(self, m, env):
        m.tick()
        r = self.a.ev(m, env)
        if r[0] == "Ok":
            e = Env(env)
            e.define(self.name, Cell(r[1]))
            return self.ok.ev(m, e)
        return self.err.ev(m, env)


class MatchSh(Expr):
    """`match s { Sh::A => …, Sh::B(x) => …, Sh::C(x, y) => … }`, or with a
    `default` arm standing for the cases it does not list."""

    prec = 0

    def __init__(self, a, arms, default):
        # arms: list of (case, names, expr); default: expr or None
        self.a, self.arms, self.default = a, arms, default

    def src(self):
        parts = []
        for case, names, e in self.arms:
            pat = "Sh::" + case + ("(" + ", ".join(names) + ")" if names else "")
            parts.append("%s => %s" % (pat, e.src()))
        if self.default is not None:
            parts.append("default => %s" % self.default.src())
        return "match %s { %s }" % (self.a.src(), ", ".join(parts))

    def ev(self, m, env):
        m.tick()
        s = self.a.ev(m, env)
        for case, names, e in self.arms:
            if s[0] == case:
                inner = Env(env)
                for n, v in zip(names, s[1:]):
                    inner.define(n, Cell(v))
                return e.ev(m, inner)
        return self.default.ev(m, env)


class Call(Expr):
    def __init__(self, fn, args):
        self.fn, self.args = fn, args

    def src(self):
        return "%s(%s)" % (self.fn, ", ".join(a.src() for a in self.args))

    def ev(self, m, env):
        m.tick()
        f = m.prog.fns[self.fn]
        return f.invoke(m, [eval_arg(m, env, a, t) for a, (_, t) in zip(self.args, f.params)])


def eval_arg(m, env, a, t):
    """An object argument named by a variable is the caller's object itself:
    the callee's writes reach the caller. Any other argument is a value."""
    v = a.ev(m, env)
    if t in OBJECT_TYPES and not isinstance(a, Var):
        return copy_val(v)
    return v


class MethodCall(Expr):
    """`p.total()` (reads) or `p.bump(d)` (writes the receiver, returns int)."""

    def __init__(self, recv, name, args):
        self.recv, self.name, self.args = recv, name, args

    def src(self):
        return "%s.%s(%s)" % (self.recv.wrap(99), self.name, ", ".join(a.src() for a in self.args))

    def ev(self, m, env):
        m.tick()
        p = self.recv.ev(m, env)
        args = [a.ev(m, env) for a in self.args]
        if self.name == "total":
            return chk(chk(p.a + p.b) + len(p.v.items))
        if self.name == "bump":
            p.a = chk(p.a + args[0])
            p.v.items.append(args[0])
            return p.a
        raise AssertionError(self.name)


class Lambda(Expr):
    prec = 0

    def __init__(self, params, caps, body):
        self.params, self.caps, self.body = params, caps, body

    def src(self):
        ps = ", ".join("int " + p for p in self.params)
        use = " use (%s)" % ", ".join(self.caps) if self.caps else ""
        return "fn (%s)%s => %s" % (ps, use, self.body.src())

    def ev(self, m, env):
        cap = Env(None)
        for c in self.caps:
            cap.define(c, Cell(copy_val(env.lookup(c).v)))
        return Closure(self.params, self.body, cap)


class CallVal(Expr):
    def __init__(self, f, args):
        self.f, self.args = f, args

    def src(self):
        return "%s(%s)" % (self.f.wrap(99), ", ".join(a.src() for a in self.args))

    def ev(self, m, env):
        m.tick()
        c = self.f.ev(m, env)
        args = [a.ev(m, env) for a in self.args]
        e = Env(c.env)
        for p, v in zip(c.params, args):
            e.define(p, Cell(v))
        return c.body.ev(m, e)


class FnRef(Expr):
    """A named function used as a value."""

    def __init__(self, fn):
        self.fn = fn

    def src(self):
        return self.fn

    def ev(self, m, env):
        f = m.prog.fns[self.fn]
        params = [n for n, _ in f.params]
        body = Call(self.fn, [Var(p) for p in params])
        return Closure(params, body, Env(None))


class Try(Expr):
    """`e?` inside a function that returns `Result<int, string>`."""

    def __init__(self, a):
        self.a = a

    def src(self):
        return "%s?" % self.a.wrap(99)

    def ev(self, m, env):
        r = self.a.ev(m, env)
        if r[0] == "Ok":
            return r[1]
        raise ReturnSignal(r)


class VecEq(Expr):
    prec = 3

    def __init__(self, a, b, neg):
        self.a, self.b, self.neg = a, b, neg

    def src(self):
        return "%s %s %s" % (self.a.wrap(99), "!=" if self.neg else "==", self.b.wrap(99))

    def ev(self, m, env):
        m.tick()
        r = self.a.ev(m, env) == self.b.ev(m, env)
        return not r if self.neg else r


class Pop(Expr):
    """`v.pop()`: an `Option<int>`, and a write to `v`."""

    def __init__(self, place):
        self.place = place

    def src(self):
        return "%s.pop()" % self.place.src()

    def ev(self, m, env):
        m.tick()
        v = self.place.ev(m, env)
        return ("S", v.items.pop()) if v.items else ("N",)


class StrLit(Expr):
    def __init__(self, v):
        self.v = v

    def src(self):
        return '"%s"' % self.v

    def ev(self, m, env):
        return self.v


class StrCat(Expr):
    prec = 8

    def __init__(self, a, b):
        self.a, self.b = a, b

    def src(self):
        return "%s + %s" % (self.a.wrap(99), self.b.wrap(99))

    def ev(self, m, env):
        m.tick()
        return self.a.ev(m, env) + self.b.ev(m, env)


class Fmt(Expr):
    """`format("%i", e)` as a string."""

    def __init__(self, a):
        self.a = a

    def src(self):
        return 'format("%%i", %s)' % self.a.src()

    def ev(self, m, env):
        m.tick()
        return str(self.a.ev(m, env))


class StrEq(Expr):
    prec = 3

    def __init__(self, a, b, neg):
        self.a, self.b, self.neg = a, b, neg

    def src(self):
        return "%s %s %s" % (self.a.wrap(99), "!=" if self.neg else "==", self.b.wrap(99))

    def ev(self, m, env):
        r = self.a.ev(m, env) == self.b.ev(m, env)
        return not r if self.neg else r


class Pick(Expr):
    """`pick(c, a, b)`: the prelude's generic `fn pick<T>(bool, T, T) -> T`."""

    def __init__(self, c, a, b):
        self.c, self.a, self.b = c, a, b

    def src(self):
        return "pick(%s, %s, %s)" % (self.c.src(), self.a.src(), self.b.src())

    def ev(self, m, env):
        m.tick()
        c = self.c.ev(m, env)
        a = self.a.ev(m, env)
        b = self.b.ev(m, env)
        return a if c else b


class ScoreE(Expr):
    """The prelude trait `Score`: `x.score()`, `Score::score(x)` or the
    bounded generic `scored(x)` (one more)."""

    def __init__(self, a, form):
        self.a, self.form = a, form

    def src(self):
        if self.form == 0:
            return "%s.score()" % self.a.wrap(99)
        if self.form == 1:
            return "Score::score(%s)" % self.a.src()
        return "scored(%s)" % self.a.src()

    def ev(self, m, env):
        m.tick()
        x = self.a.ev(m, env)
        if isinstance(x, ObjV):
            r = chk(chk(x.a * 2) + len(x.v.items))
        elif x[0] == "A":
            r = 1
        elif x[0] == "B":
            r = x[1]
        else:
            r = chk(x[1] - x[2])
        return chk(r + 1) if self.form == 2 else r


# ---------------------------------------------------------------- statements


class Stmt:
    pass


class Let(Stmt):
    def __init__(self, name, t, e, annotate=False, borrow=False):
        self.name, self.t, self.e, self.annotate, self.borrow = name, t, e, annotate, borrow

    def lines(self, ind):
        ann = ": " + tsrc(self.t) if self.annotate else ""
        mut = "mut " if self.borrow else ""
        return [ind + "let %s%s = %s%s;" % (self.name, ann, mut, self.e.src())]

    def run(self, m, env):
        m.tick()
        v = self.e.ev(m, env)
        env.define(self.name, Cell(v if self.borrow else copy_val(v)))


class Assign(Stmt):
    def __init__(self, place, op, e):
        self.place, self.op, self.e = place, op, e

    def lines(self, ind):
        return [ind + "%s %s %s;" % (self.place.src(), self.op, self.e.src())]

    def run(self, m, env):
        # A plain assignment runs its right side first, then the place
        # (`v[i()] = e()` calls `e` before `i`); a compound one reads the
        # place first, then the right side.
        m.tick()
        p = self.place
        if self.op == "=":
            x = copy_val(self.e.ev(m, env))
            if isinstance(p, Var):
                env.lookup(p.name).v = x
            elif isinstance(p, Index):
                vec = p.a.ev(m, env)
                i = p.i.ev(m, env)
                if i < 0 or i >= len(vec.items):
                    raise Panic("index out of bounds")
                vec.items[i] = x
            else:
                setattr(p.a.ev(m, env), p.f, x)
            return
        if isinstance(p, Var):
            cell = env.lookup(p.name)
            old = cell.v
            cell.v = compound(self.op, old, self.e.ev(m, env))
        elif isinstance(p, Index):
            vec = p.a.ev(m, env)
            i = p.i.ev(m, env)
            if i < 0 or i >= len(vec.items):
                raise Panic("index out of bounds")
            old = vec.items[i]
            n = len(vec.items)
            x = self.e.ev(m, env)
            if len(vec.items) != n:
                raise Unmodelled()
            vec.items[i] = compound(self.op, old, x)
        else:
            obj = p.a.ev(m, env)
            old = getattr(obj, p.f)
            setattr(obj, p.f, compound(self.op, old, self.e.ev(m, env)))


def compound(op, a, b):
    return apply(op[:-1], a, b)


class Push(Stmt):
    def __init__(self, place, e):
        self.place, self.e = place, e

    def lines(self, ind):
        return [ind + "%s.push(%s);" % (self.place.src(), self.e.src())]

    def run(self, m, env):
        m.tick()
        v = self.place.ev(m, env)
        x = self.e.ev(m, env)
        v.items.append(copy_val(x))


class ExprStmt(Stmt):
    def __init__(self, e):
        self.e = e

    def lines(self, ind):
        return [ind + "let _ = %s;" % self.e.src()]

    def run(self, m, env):
        self.e.ev(m, env)


class Print(Stmt):
    def __init__(self, e, t):
        self.e, self.t = e, t

    def lines(self, ind):
        if self.t == INT:
            return [ind + 'out(format("%%i", %s));' % self.e.src()]
        if self.t == STR:
            return [ind + 'out(%s);' % self.e.src()]
        return [ind + 'out(format("%%v", %s));' % self.e.src()]

    def run(self, m, env):
        m.tick()
        v = self.e.ev(m, env)
        if self.t == INT:
            s = str(v)
        elif self.t == BOOL:
            s = "true" if v else "false"
        elif self.t in (VEC, VV):
            s = v.show()
        elif self.t == OPT:
            s = show_opt(v)
        elif self.t == TUP:
            s = "(%d, %d)" % v
        elif self.t == STR:
            s = v
        else:
            raise AssertionError(self.t)
        m.out.append(s)


class If(Stmt):
    def __init__(self, c, then, els):
        self.c, self.then, self.els = c, then, els

    def lines(self, ind):
        out = [ind + "if %s {" % self.c.src()]
        for s in self.then:
            out += s.lines(ind + "    ")
        if self.els:
            out.append(ind + "} else {")
            for s in self.els:
                out += s.lines(ind + "    ")
        out.append(ind + "}")
        return out

    def run(self, m, env):
        m.tick()
        run_block(m, Env(env), self.then if self.c.ev(m, env) else self.els)


class While(Stmt):
    """`let i = 0; while i < n { i += 1; body }` with a fresh counter."""

    def __init__(self, ctr, n, body):
        self.ctr, self.n, self.body = ctr, n, body

    def lines(self, ind):
        out = [ind + "let %s = 0;" % self.ctr, ind + "while %s < %s {" % (self.ctr, self.n.src()),
               ind + "    %s += 1;" % self.ctr]
        for s in self.body:
            out += s.lines(ind + "    ")
        out.append(ind + "}")
        return out

    def run(self, m, env):
        cell = Cell(0)
        env.define(self.ctr, cell)
        while True:
            m.tick()
            if not cell.v < self.n.ev(m, env):
                break
            cell.v += 1
            try:
                run_block(m, Env(env), self.body)
            except BreakSignal:
                break
            except ContinueSignal:
                pass


class ForRange(Stmt):
    def __init__(self, var, lo, hi, inclusive, body):
        self.var, self.lo, self.hi, self.inclusive, self.body = var, lo, hi, inclusive, body

    def lines(self, ind):
        op = "..=" if self.inclusive else ".."
        out = [ind + "for %s in %s%s%s {" % (self.var, self.lo.wrap(99), op, self.hi.wrap(99))]
        for s in self.body:
            out += s.lines(ind + "    ")
        out.append(ind + "}")
        return out

    def run(self, m, env):
        lo = self.lo.ev(m, env)
        hi = self.hi.ev(m, env)
        if self.inclusive:
            hi += 1
        for i in range(lo, hi):
            m.tick()
            e = Env(env)
            e.define(self.var, Cell(i))
            try:
                run_block(m, e, self.body)
            except BreakSignal:
                break
            except ContinueSignal:
                pass


class ForVec(Stmt):
    """`for x in v`: walks the value `v` had when the loop began."""

    def __init__(self, var, vec, body):
        self.var, self.vec, self.body = var, vec, body

    def lines(self, ind):
        out = [ind + "for %s in %s {" % (self.var, self.vec.src())]
        for s in self.body:
            out += s.lines(ind + "    ")
        out.append(ind + "}")
        return out

    def run(self, m, env):
        items = list(self.vec.ev(m, env).items)
        for x in items:
            m.tick()
            e = Env(env)
            e.define(self.var, Cell(x))
            try:
                run_block(m, e, self.body)
            except BreakSignal:
                break
            except ContinueSignal:
                pass


class Jump(Stmt):
    def __init__(self, c, kind):
        self.c, self.kind = c, kind

    def lines(self, ind):
        return [ind + "if %s {" % self.c.src(), ind + "    %s;" % self.kind, ind + "}"]

    def run(self, m, env):
        if self.c.ev(m, env):
            raise BreakSignal() if self.kind == "break" else ContinueSignal()


class Return(Stmt):
    def __init__(self, e, cond=None):
        self.e, self.cond = e, cond

    def lines(self, ind):
        if self.cond is None:
            return [ind + "return %s;" % self.e.src()]
        return [ind + "if %s {" % self.cond.src(), ind + "    return %s;" % self.e.src(), ind + "}"]

    def run(self, m, env):
        if self.cond is None or self.cond.ev(m, env):
            raise ReturnSignal(copy_val(self.e.ev(m, env)))


class Raise(Stmt):
    def __init__(self, cond, msg):
        self.cond, self.msg = cond, msg

    def lines(self, ind):
        return [ind + "if %s {" % self.cond.src(), ind + '    raise "%s";' % self.msg, ind + "}"]

    def run(self, m, env):
        if self.cond.ev(m, env):
            raise ReturnSignal(("Err", self.msg))


class MatchStmt(Stmt):
    def __init__(self, a, arms):
        self.a, self.arms = a, arms  # arms: (case, names, [stmts])

    def lines(self, ind):
        out = [ind + "match %s {" % self.a.src()]
        for case, names, body in self.arms:
            pat = "Sh::" + case + ("(" + ", ".join(names) + ")" if names else "")
            out.append(ind + "    %s => {" % pat)
            for s in body:
                out += s.lines(ind + "        ")
            out.append(ind + "    },")
        out.append(ind + "}")
        return out

    def run(self, m, env):
        m.tick()
        s = self.a.ev(m, env)
        for case, names, body in self.arms:
            if s[0] == case:
                e = Env(env)
                for n, v in zip(names, s[1:]):
                    e.define(n, Cell(v))
                run_block(m, e, body)
                return


class PanicStmt(Stmt):
    def __init__(self, cond, msg):
        self.cond, self.msg = cond, msg

    def lines(self, ind):
        return [ind + "if %s {" % self.cond.src(), ind + '    panic "%s";' % self.msg, ind + "}"]

    def run(self, m, env):
        if self.cond.ev(m, env):
            raise Panic(self.msg)


class LetTup(Stmt):
    def __init__(self, a, b, e):
        self.a, self.b, self.e = a, b, e

    def lines(self, ind):
        return [ind + "let (%s, %s) = %s;" % (self.a, self.b, self.e.src())]

    def run(self, m, env):
        m.tick()
        x, y = self.e.ev(m, env)
        env.define(self.a, Cell(x))
        env.define(self.b, Cell(y))


class IfLet(Stmt):
    def __init__(self, name, o, then, els):
        self.name, self.o, self.then, self.els = name, o, then, els

    def lines(self, ind):
        out = [ind + "if let Option::Some(%s) = %s {" % (self.name, self.o.src())]
        for s in self.then:
            out += s.lines(ind + "    ")
        if self.els:
            out.append(ind + "} else {")
            for s in self.els:
                out += s.lines(ind + "    ")
        out.append(ind + "}")
        return out

    def run(self, m, env):
        m.tick()
        o = self.o.ev(m, env)
        e = Env(env)
        if o[0] == "S":
            e.define(self.name, Cell(o[1]))
            run_block(m, e, self.then)
        else:
            run_block(m, e, self.els)


class WhileLetPop(Stmt):
    """`while let Option::Some(x) = v.pop() { … }`: drains `v`."""

    def __init__(self, name, vec, body):
        self.name, self.vec, self.body = name, vec, body

    def lines(self, ind):
        out = [ind + "while let Option::Some(%s) = %s.pop() {" % (self.name, self.vec)]
        for s in self.body:
            out += s.lines(ind + "    ")
        out.append(ind + "}")
        return out

    def run(self, m, env):
        cell = env.lookup(self.vec)
        while True:
            m.tick()
            v = cell.v
            if not v.items:
                break
            x = v.items.pop()
            e = Env(env)
            e.define(self.name, Cell(x))
            try:
                run_block(m, e, self.body)
            except BreakSignal:
                break
            except ContinueSignal:
                pass


class ForGen(Stmt):
    """`for x in steps(lo, n, step)`: the prelude generator yields
    `lo + i * step` for `i` in `0..n`, computing each value on resume."""

    def __init__(self, var, lo, n, step, body):
        self.var, self.lo, self.n, self.step, self.body = var, lo, n, step, body

    def lines(self, ind):
        out = [ind + "for %s in steps(%s, %s, %s) {" % (self.var, self.lo.src(), self.n.src(), self.step.src())]
        for s in self.body:
            out += s.lines(ind + "    ")
        out.append(ind + "}")
        return out

    def run(self, m, env):
        lo = self.lo.ev(m, env)
        n = self.n.ev(m, env)
        step = self.step.ev(m, env)
        i = 0
        while i < n:
            m.tick()
            x = chk(lo + chk(i * step))
            e = Env(env)
            e.define(self.var, Cell(x))
            try:
                run_block(m, e, self.body)
            except BreakSignal:
                break
            except ContinueSignal:
                pass
            i += 1


def run_block(m, env, stmts):
    for s in stmts:
        s.run(m, env)


# ---------------------------------------------------------------- program


class Fn:
    def __init__(self, name, params, ret, body):
        self.name, self.params, self.ret, self.body = name, params, ret, body

    def lines(self):
        ps = ", ".join("%s %s" % (tsrc(t), n) for n, t in self.params)
        out = ["fn %s(%s) -> %s {" % (self.name, ps, tsrc(self.ret))]
        for s in self.body:
            out += s.lines("    ")
        out.append("}")
        return out

    def invoke(self, m, args):
        m.depth += 1
        if m.depth > 200:
            raise OutOfFuel()
        env = Env(None)
        for (n, _), v in zip(self.params, args):
            env.define(n, Cell(v))
        try:
            run_block(m, env, self.body)
        except ReturnSignal as r:
            v = r.value
            if self.ret == RES and not (isinstance(v, tuple) and v and v[0] in ("Ok", "Err")):
                v = ("Ok", v)
            return v
        finally:
            m.depth -= 1
        raise AssertionError("function %s fell through" % self.name)


PRELUDE = """use io::{stdout, write};
use string::{format, to_bytes};

fn none() -> Option<int> {
    return Option::None;
}

fn out(string s) {
    let _ = write(stdout(), to_bytes(s + "\\n"));
}

class P {
    pub a: int,
    pub b: int,
    pub v: Vec<int>,
}

impl P {
    pub fn total() -> int {
        return self.a + self.b + self.v.len();
    }

    pub fn bump(int d) -> int {
        self.a += d;
        self.v.push(d);
        return self.a;
    }
}

enum Sh {
    A,
    B(int),
    C(int, int),
}

fn pick<T>(bool c, T a, T b) -> T {
    if c {
        return a;
    }
    return b;
}

trait Score<S> {
    fn score(S x) -> int {}
}

impl Score for P {
    pub fn score(P p) -> int {
        return p.a * 2 + p.v.len();
    }
}

impl Score for Sh {
    pub fn score(Sh s) -> int {
        return match s {
            Sh::A => 1,
            Sh::B(x) => x,
            Sh::C(x, y) => x - y,
        };
    }
}

fn scored<T: Score>(T x) -> int {
    return x.score() + 1;
}

gen fn steps(int lo, int n, int step) {
    let i = 0;
    while i < n {
        yield lo + i * step;
        i += 1;
    }
}
"""


class Program:
    def __init__(self, fns, main):
        self.fns = {f.name: f for f in fns}
        self.order = fns
        self.main = main

    def src(self):
        out = [PRELUDE]
        for f in self.order:
            out += f.lines()
            out.append("")
        out.append("fn main() {")
        for s in self.main:
            out += s.lines("    ")
        out.append("}")
        return "\n".join(out) + "\n"

    def expect(self, fuel=200000):
        """(stdout lines, panic kind or None), or None when the program runs
        out of fuel (too slow to be worth running)."""
        m = Machine(self, fuel)
        m.depth = 0
        try:
            run_block(m, Env(None), self.main)
        except Panic as p:
            return m.out, p.kind
        except (OutOfFuel, RecursionError, Unmodelled):
            return None
        return m.out, None


# ---------------------------------------------------------------- generator


class Scope:
    def __init__(self, parent=None):
        self.parent = parent
        self.vars = []  # (name, type, flags)

    def all(self):
        s, out, seen = self, [], set()
        while s is not None:
            for v in reversed(s.vars):
                if v[0] not in seen:
                    seen.add(v[0])
                    out.append(v)
            s = s.parent
        return out


class Gen:
    def __init__(self, seed, size=1.0):
        self.r = random.Random(seed)
        self.size = size
        self.counter = 0
        self.fns = []  # Fn objects already made (callable from later ones)
        self.ret_res = False  # in a Result-returning function
        self.loop_depth = 0
        self.stmt_budget = 0

    def fresh(self, prefix="v"):
        self.counter += 1
        return "%s%d" % (prefix, self.counter)

    def chance(self, p):
        return self.r.random() < p

    # ---- leaves

    def small(self):
        r = self.r.random()
        if r < 0.75:
            return self.r.randint(-3, 9)
        if r < 0.9:
            return self.r.choice([10, 16, 31, 63, 64, 100, 255, 256, 1000, -1000, 12345])
        return self.r.choice([INT_MAX, INT_MIN, INT_MAX - 1, INT_MIN + 1, 1 << 32, 1 << 62, -(1 << 62),
                              3037000499, 3037000500])

    def vars_of(self, scope, t, writable=False):
        out = []
        for name, vt, fl in scope.all():
            if vt == t and (not writable or "ro" not in fl):
                out.append(name)
        return out

    # ---- expressions

    def expr(self, scope, t, d):
        if t == INT:
            return self.int_expr(scope, d)
        if t == BOOL:
            return self.bool_expr(scope, d)
        if t == VEC:
            return self.vec_expr(scope, d)
        if t == OBJ:
            vs = self.vars_of(scope, OBJ)
            if vs and self.chance(0.5):
                return Var(self.r.choice(vs))
            return NewP(self.int_expr(scope, d - 1), self.int_expr(scope, d - 1), self.vec_expr(scope, d - 1))
        if t == OPT:
            return self.opt_expr(scope, d)
        if t == SH:
            vs = self.vars_of(scope, SH)
            if vs and self.chance(0.4):
                return Var(self.r.choice(vs))
            c = self.r.choice("ABC")
            return ShE(c, [self.int_expr(scope, d - 1) for _ in range({"A": 0, "B": 1, "C": 2}[c])])
        if t == TUP:
            vs = self.vars_of(scope, TUP)
            if vs and self.chance(0.4):
                return Var(self.r.choice(vs))
            return TupLit(self.int_expr(scope, d - 1), self.int_expr(scope, d - 1))
        if t == RES:
            return self.res_call(scope, d)
        if t == STR:
            return self.str_expr(scope, d)
        if t == VV:
            vs = self.vars_of(scope, VV)
            if vs:
                return Var(self.r.choice(vs))
            return VecLit([])
        if isinstance(t, tuple):
            return self.fn_value(scope, t, d)
        raise AssertionError(t)

    def int_expr(self, scope, d):
        r = self.r
        if d <= 0 or r.random() < 0.18:
            ints = self.vars_of(scope, INT)
            if ints and r.random() < 0.7:
                return Var(r.choice(ints))
            return Lit(self.small())
        choices = [
            ("bin", 30), ("safe_div", 6), ("shift", 5), ("un", 4), ("if", 5), ("pow", 2),
            ("cast", 2), ("boolint", 2), ("fmtlen", 2), ("len", 4), ("index", 5),
            ("opt", 5), ("res", 4), ("sh", 5), ("tup", 3), ("field", 4), ("method", 3),
            ("call", 8), ("lambda", 4), ("pop", 2), ("strlen", 3), ("score", 3), ("pick", 2),
            ("vvidx", 3), ("vvlen", 2),
        ]
        k = weighted(r, choices)
        if k == "bin":
            op = r.choice(["+", "+", "-", "-", "*", "&", "|", "^", "%", "/"])
            return Bin(op, self.int_expr(scope, d - 1), self.int_expr(scope, d - 1))
        if k == "safe_div":
            # `a / (b | 1)` never divides by zero.
            op = r.choice(["/", "%"])
            return Bin(op, self.int_expr(scope, d - 1), Bin("|", self.int_expr(scope, d - 1), Lit(1)))
        if k == "shift":
            op = r.choice(["<<", ">>"])
            cnt = self.int_expr(scope, d - 1)
            ints = self.vars_of(scope, INT)
            if r.random() < 0.15 and ints:
                # Unmasked, so it may trap; a constant out-of-range count is a
                # compile error (E0131), so only a variable.
                cnt = Var(r.choice(ints))
            else:
                cnt = Bin("&", cnt, Lit(63))
            return Bin(op, self.int_expr(scope, d - 1), cnt)
        if k == "un":
            return Un(r.choice(["-", "~"]), self.int_expr(scope, d - 1))
        if k == "if":
            return IfE(self.bool_expr(scope, d - 1), self.int_expr(scope, d - 1), self.int_expr(scope, d - 1))
        if k == "pow":
            return Pow(self.int_expr(scope, d - 1), Lit(r.randint(0, 5)))
        if k == "cast":
            a = self.int_expr(scope, d - 1)
            if is_const(a):
                # A constant out of 0..=255 `as byte` is a compile error.
                a = Lit(r.randint(0, 255))
            return CastByte(a)
        if k == "boolint":
            return BoolInt(self.bool_expr(scope, d - 1))
        if k == "fmtlen":
            return FmtLen(self.int_expr(scope, d - 1))
        if k == "len":
            return Len(self.vec_expr(scope, d - 1))
        if k == "index":
            v = self.vec_expr(scope, d - 1)
            if isinstance(v, VecLit):
                # A fixed array: a constant index out of range is a compile
                # error (E0400), so index it in range.
                if not v.items:
                    v.items.append(Lit(self.small()))
                return Index(v, Lit(r.randrange(len(v.items))))
            i = Lit(r.randint(0, 3)) if r.random() < 0.6 else self.int_expr(scope, d - 1)
            return Index(v, i)
        if k == "opt":
            o = self.opt_expr(scope, d - 1)
            form = r.randint(0, 2)
            if form == 0:
                return UnwrapOr(o, self.int_expr(scope, d - 1))
            if form == 1:
                return Coalesce(o, self.int_expr(scope, d - 1))
            name = self.fresh("x")
            inner = Scope(scope)
            inner.vars.append((name, INT, ()))
            return MatchOpt(o, name, self.int_expr(inner, d - 1), self.int_expr(scope, d - 1))
        if k == "res":
            if not self.res_fns():
                return Lit(self.small())
            rc = self.res_call(scope, d - 1)
            if self.ret_res and r.random() < 0.4:
                return Try(rc)
            if r.random() < 0.5:
                return UnwrapOr(rc, self.int_expr(scope, d - 1))
            name = self.fresh("x")
            inner = Scope(scope)
            inner.vars.append((name, INT, ()))
            return MatchRes(rc, name, self.int_expr(inner, d - 1), self.int_expr(scope, d - 1))
        if k == "sh":
            s = self.expr(scope, SH, d - 1)
            cases = ["A", "B", "C"]
            r.shuffle(cases)
            keep = cases if r.random() < 0.6 else cases[: r.randint(1, 2)]
            arms = []
            for c in keep:
                names = [self.fresh("y") for _ in range({"A": 0, "B": 1, "C": 2}[c])]
                inner = Scope(scope)
                for n in names:
                    inner.vars.append((n, INT, ()))
                arms.append([c, names, self.int_expr(inner, d - 1)])
            default = None if len(keep) == 3 else self.int_expr(scope, d - 1)
            return MatchSh(s, arms, default)
        if k == "tup":
            return TupIdx(self.expr(scope, TUP, d - 1), r.randint(0, 1))
        if k == "field":
            objs = self.vars_of(scope, OBJ)
            if not objs:
                return Lit(self.small())
            f = r.choice(["a", "b"])
            return Field(Var(r.choice(objs)), f)
        if k == "method":
            objs = self.vars_of(scope, OBJ, writable=True)
            if not objs:
                return Lit(self.small())
            if r.random() < 0.5:
                return MethodCall(Var(r.choice(objs)), "total", [])
            return MethodCall(Var(r.choice(objs)), "bump", [self.int_expr(scope, d - 1)])
        if k == "call":
            fns = [f for f in self.fns if f.ret == INT]
            if not fns:
                return Lit(self.small())
            f = r.choice(fns)
            args = self.call_args(scope, f, d - 1)
            if args is None:
                return Lit(self.small())
            return Call(f.name, args)
        if k == "lambda":
            fvs = [(n, t) for n, t, _ in scope.all() if isinstance(t, tuple)]
            if not fvs:
                return Lit(self.small())
            n, t = r.choice(fvs)
            return CallVal(Var(n), [self.int_expr(scope, d - 1) for _ in range(t[1])])
        if k == "pop":
            vs = self.vars_of(scope, VEC, writable=True)
            if not vs:
                return Lit(self.small())
            return Coalesce(Pop(Var(r.choice(vs))), Lit(self.small()))
        if k == "strlen":
            return Len(self.str_expr(scope, d - 1))
        if k == "score":
            t = r.choice([OBJ, SH])
            if t == OBJ and not self.vars_of(scope, OBJ):
                t = SH
            return ScoreE(self.expr(scope, t, d - 1), r.randint(0, 2))
        if k == "pick":
            return Pick(self.bool_expr(scope, d - 1), self.int_expr(scope, d - 1), self.int_expr(scope, d - 1))
        if k == "vvidx":
            el = self.vv_elem(scope, d)
            if el is None:
                return Lit(self.small())
            return Index(el, Lit(r.randint(0, 2)))
        if k == "vvlen":
            el = self.vv_elem(scope, d)
            if el is None:
                return Lit(self.small())
            return Len(el if r.random() < 0.6 else el.a)
        raise AssertionError(k)

    def bool_expr(self, scope, d):
        r = self.r
        if d <= 0 or r.random() < 0.15:
            bs = self.vars_of(scope, BOOL)
            if bs and r.random() < 0.6:
                return Var(r.choice(bs))
            return Lit(r.random() < 0.5)
        k = weighted(r, [("cmp", 10), ("logic", 4), ("not", 1), ("some", 2), ("veq", 2), ("streq", 1)])
        if k == "cmp":
            return Bin(r.choice(["==", "!=", "<", "<=", ">", ">="]), self.int_expr(scope, d - 1),
                       self.int_expr(scope, d - 1))
        if k == "logic":
            return Bin(r.choice(["&&", "||"]), self.bool_expr(scope, d - 1), self.bool_expr(scope, d - 1))
        if k == "not":
            return Un("!", self.bool_expr(scope, d - 1))
        if k == "some":
            return IsSome(self.opt_expr(scope, d - 1))
        if k == "streq":
            return StrEq(self.str_expr(scope, d - 1), self.str_expr(scope, d - 1), r.random() < 0.3)
        vs = self.vars_of(scope, VEC)
        if not vs:
            return Lit(r.random() < 0.5)
        # `v == [1, 2]` is a type error (a `Vec` against a fixed array): compare
        # two `Vec` values.
        b = self.vec_expr(scope, d - 1)
        if isinstance(b, VecLit):
            b = Var(r.choice(vs))
        return VecEq(Var(r.choice(vs)), b, r.random() < 0.3)

    def vec_expr(self, scope, d):
        r = self.r
        vs = self.vars_of(scope, VEC)
        if vs and (d <= 0 or r.random() < 0.6):
            return Var(r.choice(vs))
        objs = self.vars_of(scope, OBJ)
        if objs and r.random() < 0.2:
            return Field(Var(r.choice(objs)), "v")
        if d > 0 and r.random() < 0.1:
            el = self.vv_elem(scope, d)
            if el is not None:
                return el
        if vs and d > 0 and r.random() < 0.08:
            return Pick(self.bool_expr(scope, d - 1), Var(r.choice(vs)), Var(r.choice(vs)))
        fns = [f for f in self.fns if f.ret == VEC]
        if fns and d > 0 and r.random() < 0.25:
            f = r.choice(fns)
            args = self.call_args(scope, f, d - 1)
            if args is not None:
                return Call(f.name, args)
        n = r.choice([0, 1, 2, 3, 3, 4, 5])
        return VecLit([self.int_expr(scope, min(d - 1, 1)) for _ in range(n)])

    def opt_expr(self, scope, d):
        r = self.r
        vs = self.vars_of(scope, OPT)
        if vs and (d <= 0 or r.random() < 0.4):
            return Var(r.choice(vs))
        k = r.randint(0, 3)
        if k == 0:
            return NoneE()
        if k == 1 or d <= 0:
            return SomeE(self.int_expr(scope, d - 1))
        if k == 2:
            fns = [f for f in self.fns if f.ret == OPT]
            if fns:
                f = r.choice(fns)
                args = self.call_args(scope, f, d - 1)
                if args is not None:
                    return Call(f.name, args)
            return SomeE(self.int_expr(scope, d - 1))
        vw = self.vars_of(scope, VEC, writable=True)
        if vw:
            return Pop(Var(r.choice(vw)))
        return NoneE()

    def str_expr(self, scope, d):
        r = self.r
        vs = self.vars_of(scope, STR)
        if vs and (d <= 0 or r.random() < 0.4):
            return Var(r.choice(vs))
        if d <= 0:
            return StrLit(r.choice(["", "a", "bc", "x-y", "hello"]))
        k = r.randint(0, 3)
        if k == 0:
            return StrLit(r.choice(["", "a", "bc", "x-y", "hello"]))
        if k == 1:
            return Fmt(self.int_expr(scope, d - 1))
        if k == 2:
            return StrCat(self.str_expr(scope, d - 1), self.str_expr(scope, d - 1))
        return Pick(self.bool_expr(scope, d - 1), self.str_expr(scope, d - 1), self.str_expr(scope, d - 1))

    def vv_elem(self, scope, d):
        """`vv[i]` of a `Vec<Vec<int>>` variable, or None."""
        vs = self.vars_of(scope, VV)
        if not vs:
            return None
        i = Lit(self.r.randint(0, 2)) if self.r.random() < 0.7 else self.int_expr(scope, d - 1)
        return Index(Var(self.r.choice(vs)), i)

    def res_fns(self):
        return [f for f in self.fns if f.ret == RES]

    def res_call(self, scope, d):
        fns = self.res_fns()
        f = self.r.choice(fns)
        args = self.call_args(scope, f, d)
        if args is None:
            return OkE(Lit(self.small()))
        return Call(f.name, args)

    def fn_value(self, scope, t, d):
        r = self.r
        named = [f for f in self.fns if f.ret == INT and len(f.params) == t[1] and all(pt == INT for _, pt in f.params)]
        if named and r.random() < 0.3:
            return FnRef(r.choice(named).name)
        params = [self.fresh("p") for _ in range(t[1])]
        inner = Scope(None)
        caps = []
        for name, vt, _ in scope.all():
            if vt in (INT, BOOL) and r.random() < 0.3 and len(caps) < 3:
                caps.append(name)
                inner.vars.append((name, vt, ("ro",)))
        for p in params:
            inner.vars.append((p, INT, ("ro",)))
        saved, self.fns = self.fns, [f for f in self.fns if f.ret == INT and all(pt == INT for _, pt in f.params)]
        saved_res, self.ret_res = self.ret_res, False
        body = self.int_expr(inner, min(d, 2))
        self.fns, self.ret_res = saved, saved_res
        return Lambda(params, caps, body)

    def call_args(self, scope, f, d):
        args = []
        used = set()
        for _, t in f.params:
            if t in OBJECT_TYPES:
                # Pass a variable (the callee may write it) or a fresh value;
                # never the same variable twice in one call.
                vs = [v for v in self.vars_of(scope, t, writable=True) if v not in used]
                if vs and self.r.random() < 0.7:
                    v = self.r.choice(vs)
                    used.add(v)
                    args.append(Var(v))
                    continue
                if t == VEC:
                    args.append(VecLit([self.int_expr(scope, 0) for _ in range(self.r.randint(0, 3))]))
                else:
                    args.append(NewP(Lit(self.small()), Lit(self.small()), VecLit([])))
                continue
            args.append(self.expr(scope, t, d))
        return args

    # ---- statements

    def block(self, scope, n, d):
        out = []
        for _ in range(n):
            if self.stmt_budget <= 0:
                break
            out.append(self.stmt(scope, d))
        return out

    def stmt(self, scope, d):
        r = self.r
        self.stmt_budget -= 1
        choices = [("let", 14), ("assign", 10), ("push", 5), ("index_set", 4), ("print", 8),
                   ("if", 6 if d > 0 else 0), ("while", 3 if d > 0 else 0), ("for", 4 if d > 0 else 0),
                   ("forvec", 3 if d > 0 else 0), ("match", 3 if d > 0 else 0), ("field_set", 3),
                   ("copy", 4), ("borrow", 2), ("call", 4), ("jump", 3 if self.loop_depth else 0),
                   ("panic", 1), ("lambda", 2), ("vvpush", 3), ("vvset", 2), ("lettup", 2),
                   ("iflet", 3 if d > 0 else 0), ("whilelet", 2 if d > 0 else 0), ("forgen", 2 if d > 0 else 0)]
        k = weighted(r, choices)
        ed = 3
        if k == "let":
            t = weighted(r, [(INT, 10), (BOOL, 2), (VEC, 4), (OBJ, 2), (OPT, 2), (SH, 2), (TUP, 1), (STR, 2),
                             (VV, 2)])
            name = self.fresh()
            e = self.expr(scope, t, ed)
            # A `[…]` literal is a fixed array: a `Vec` binding names its type.
            ann = t in (VEC, VV) or isinstance(e, NoneE) or r.random() < 0.15
            if ann and isinstance(e, NoneE):
                e.bare = True
            st = Let(name, t, e, annotate=ann)
            scope.vars.append((name, t, ()))
            return st
        if k == "lambda":
            n = r.randint(1, 2)
            t = ("fn", n)
            name = self.fresh("g")
            st = Let(name, t, self.fn_value(scope, t, ed), annotate=r.random() < 0.3)
            scope.vars.append((name, t, ("ro",)))
            return st
        if k == "assign":
            ints = self.vars_of(scope, INT, writable=True)
            if not ints:
                return self.stmt(scope, d)
            op = r.choice(["=", "=", "+=", "-=", "*=", "^=", "|=", "&="])
            return Assign(Var(r.choice(ints)), op, self.int_expr(scope, ed))
        if k == "push":
            vs = self.vars_of(scope, VEC, writable=True)
            objs = self.vars_of(scope, OBJ, writable=True)
            if objs and r.random() < 0.25:
                return Push(Field(Var(r.choice(objs)), "v"), self.int_expr(scope, ed))
            if not vs:
                return self.stmt(scope, d)
            return Push(Var(r.choice(vs)), self.int_expr(scope, ed))
        if k == "index_set":
            vs = self.vars_of(scope, VEC, writable=True)
            if not vs:
                return self.stmt(scope, d)
            v = Var(r.choice(vs))
            i = Lit(r.randint(0, 3)) if r.random() < 0.7 else self.int_expr(scope, 2)
            op = r.choice(["=", "=", "+=", "-="])
            return Assign(Index(v, i), op, self.int_expr(scope, ed))
        if k == "field_set":
            objs = self.vars_of(scope, OBJ, writable=True)
            if not objs:
                return self.stmt(scope, d)
            o = Var(r.choice(objs))
            if r.random() < 0.2:
                return Assign(Field(o, "v"), "=", self.vec_expr(scope, 2))
            return Assign(Field(o, r.choice(["a", "b"])), r.choice(["=", "+="]), self.int_expr(scope, ed))
        if k == "print":
            t = weighted(r, [(INT, 10), (BOOL, 2), (VEC, 4), (OPT, 2), (TUP, 1), (STR, 2), (VV, 1)])
            if t == VV and not self.vars_of(scope, VV):
                t = INT
            e = self.expr(scope, t, ed)
            if isinstance(e, VecLit) and not e.items:
                # `format("%v", Vec::new())`: E0801, no element type to show.
                e.items.append(Lit(self.small()))
            return Print(e, t)
        if k == "copy":
            # `let w = v;` then a write to `w` must not show in `v`.
            t = r.choice([VEC, OBJ])
            vs = self.vars_of(scope, t)
            if not vs:
                return self.stmt(scope, d)
            name = self.fresh("w")
            scope.vars.append((name, t, ()))
            return Let(name, t, Var(r.choice(vs)))
        if k == "borrow":
            t = r.choice([VEC, OBJ])
            vs = self.vars_of(scope, t, writable=True)
            if not vs:
                return self.stmt(scope, d)
            src = r.choice(vs)
            name = self.fresh("m")
            # Neither name is reassigned afterwards: a reassignment of either
            # one would end the borrow, which the model does not follow.
            mark_ro_assign(scope, src)
            scope.vars.append((name, t, ("noassign",)))
            return Let(name, t, Var(src), borrow=True)
        if k == "call":
            fns = [f for f in self.fns if f.ret != RES or True]
            if not fns:
                return self.stmt(scope, d)
            f = r.choice(fns)
            args = self.call_args(scope, f, 2)
            if args is None:
                return self.stmt(scope, d)
            return ExprStmt(Call(f.name, args))
        if k == "if":
            c = self.bool_expr(scope, 2)
            then = self.block(Scope(scope), r.randint(1, 4), d - 1)
            els = self.block(Scope(scope), r.randint(0, 3), d - 1) if r.random() < 0.6 else []
            return If(c, then, els)
        if k == "while":
            ctr = self.fresh("i")
            n = Lit(r.randint(0, 6))
            inner = Scope(scope)
            inner.vars.append((ctr, INT, ("ro",)))
            scope.vars.append((ctr, INT, ("ro",)))
            self.loop_depth += 1
            body = self.block(inner, r.randint(1, 4), d - 1)
            self.loop_depth -= 1
            return While(ctr, n, body)
        if k == "for":
            var = self.fresh("k")
            lo = Lit(r.randint(-2, 3))
            hi = Lit(r.randint(0, 6)) if r.random() < 0.8 else self.int_expr(scope, 1)
            if not isinstance(hi, Lit):
                hi = Bin("%", hi, Lit(7))
            inner = Scope(scope)
            inner.vars.append((var, INT, ("ro",)))
            self.loop_depth += 1
            body = self.block(inner, r.randint(1, 4), d - 1)
            self.loop_depth -= 1
            return ForRange(var, lo, hi, r.random() < 0.3, body)
        if k == "forvec":
            vs = self.vars_of(scope, VEC)
            if not vs:
                return self.stmt(scope, d)
            var = self.fresh("e")
            inner = Scope(scope)
            inner.vars.append((var, INT, ("ro",)))
            self.loop_depth += 1
            body = self.block(inner, r.randint(1, 4), d - 1)
            self.loop_depth -= 1
            return ForVec(var, Var(r.choice(vs)), body)
        if k == "match":
            s = self.expr(scope, SH, 2)
            arms = []
            for c in "ABC":
                names = [self.fresh("y") for _ in range({"A": 0, "B": 1, "C": 2}[c])]
                inner = Scope(scope)
                for n in names:
                    inner.vars.append((n, INT, ("ro",)))
                arms.append([c, names, self.block(inner, r.randint(0, 3), d - 1)])
            return MatchStmt(s, arms)
        if k == "jump":
            return Jump(self.bool_expr(scope, 2), r.choice(["break", "continue"]))
        if k == "vvpush":
            vs = self.vars_of(scope, VV, writable=True)
            if not vs:
                return self.stmt(scope, d)
            if r.random() < 0.4:
                el = self.vv_elem(scope, ed)
                return Push(el, self.int_expr(scope, ed))
            src = self.vec_expr(scope, 2)
            if isinstance(src, VecLit) and not src.items:
                src.items.append(Lit(self.small()))
            return Push(Var(r.choice(vs)), src)
        if k == "vvset":
            el = self.vv_elem(scope, ed)
            if el is None or "ro" in dict((n, f) for n, _, f in scope.all()).get(el.a.name, ()):
                return self.stmt(scope, d)
            return Assign(Index(el, Lit(r.randint(0, 2))), r.choice(["=", "+="]), self.int_expr(scope, ed))
        if k == "lettup":
            a, b = self.fresh(), self.fresh()
            st = LetTup(a, b, self.expr(scope, TUP, ed))
            scope.vars.append((a, INT, ()))
            scope.vars.append((b, INT, ()))
            return st
        if k == "iflet":
            name = self.fresh("x")
            o = self.opt_expr(scope, 2)
            inner = Scope(scope)
            inner.vars.append((name, INT, ("ro",)))
            then = self.block(inner, r.randint(1, 3), d - 1)
            els = self.block(Scope(scope), r.randint(0, 2), d - 1)
            return IfLet(name, o, then, els)
        if k == "whilelet":
            vs = self.vars_of(scope, VEC, writable=True)
            if not vs:
                return self.stmt(scope, d)
            v = r.choice(vs)
            name = self.fresh("x")
            inner = Scope(scope)
            inner.vars.append((name, INT, ("ro",)))
            # The body neither grows nor rebinds `v`, so the loop ends.
            inner.vars.append((v, VEC, ("ro",)))
            self.loop_depth += 1
            body = self.block(inner, r.randint(1, 3), d - 1)
            self.loop_depth -= 1
            return WhileLetPop(name, v, body)
        if k == "forgen":
            var = self.fresh("k")
            inner = Scope(scope)
            inner.vars.append((var, INT, ("ro",)))
            self.loop_depth += 1
            body = self.block(inner, r.randint(1, 3), d - 1)
            self.loop_depth -= 1
            step = Lit(self.small()) if r.random() < 0.8 else self.int_expr(scope, 1)
            return ForGen(var, self.int_expr(scope, 1), Lit(r.randint(0, 5)), step, body)
        if k == "panic":
            return PanicStmt(Bin("==", self.int_expr(scope, 2), Lit(self.r.randint(-50, 50) * 7919)), "boom")
        raise AssertionError(k)

    # ---- functions

    def function(self, idx):
        r = self.r
        name = "f%d" % idx
        ret = weighted(r, [(INT, 10), (VEC, 2), (OPT, 2), (RES, 3)])
        nparams = r.randint(0, 4)
        params = []
        for j in range(nparams):
            t = weighted(r, [(INT, 10), (BOOL, 2), (VEC, 4), (OBJ, 2), (OPT, 2), (SH, 2), (TUP, 1)])
            params.append(("a%d" % j, t))
        pscope = Scope()
        for n, t in params:
            pscope.vars.append((n, t, ("ro",)))
        scope = Scope()
        for n, t in params:
            # Object parameters can be written (the caller sees it) but are
            # never rebound; scalars are left alone too.
            scope.vars.append((n, t, ("noassign",) if t in OBJECT_TYPES else ("ro",)))
        self.ret_res = ret == RES
        self.loop_depth = 0
        self.stmt_budget = int(r.randint(2, 10) * self.size)
        body = self.block(scope, self.stmt_budget, 2)
        if ret == RES:
            for _ in range(r.randint(0, 2)):
                pos = r.randint(0, len(body))
                body.insert(pos, Raise(self.bool_expr(scope if pos == len(body) else pscope, 1), "e%d" % idx))
        if r.random() < 0.3:
            body.append(Return(self.ret_expr(scope, ret), self.bool_expr(scope, 2)))
        body.append(Return(self.ret_expr(scope, ret)))
        self.ret_res = False
        return Fn(name, params, ret, body)

    def ret_expr(self, scope, ret):
        if ret == RES:
            return self.int_expr(scope, 3)
        e = self.expr(scope, ret, 3)
        if isinstance(e, NoneE):
            e.bare = True
        return e

    def program(self):
        nfns = self.r.randint(0, int(6 * self.size) + 1)
        fns = []
        for i in range(nfns):
            f = self.function(i)
            fns.append(f)
            self.fns.append(f)
        scope = Scope()
        self.loop_depth = 0
        self.stmt_budget = int(self.r.randint(10, 40) * self.size)
        main = self.block(scope, self.stmt_budget, 3)
        # Print every int, Vec and Option still in scope at the end.
        for name, t, _ in scope.all():
            if t in (INT, VEC, OPT, TUP, BOOL, STR, VV):
                main.append(Print(Var(name), t))
            elif t == OBJ:
                main.append(Print(Field(Var(name), "a"), INT))
                main.append(Print(Field(Var(name), "v"), VEC))
        return Program(fns, main)


def is_const(e):
    """No variable, call or other run-time input anywhere under `e`."""
    if isinstance(e, (Var, Call, CallVal, MethodCall, Pop, FnRef)):
        return False
    for v in vars(e).values():
        if isinstance(v, Expr) and not is_const(v):
            return False
        if isinstance(v, list) and any(isinstance(x, Expr) and not is_const(x) for x in v):
            return False
    return True


def mark_ro_assign(scope, name):
    s = scope
    while s is not None:
        for i, (n, t, fl) in enumerate(s.vars):
            if n == name:
                s.vars[i] = (n, t, tuple(fl) + ("noassign",))
                return
        s = s.parent


def weighted(r, choices):
    total = sum(w for _, w in choices)
    x = r.random() * total
    for k, w in choices:
        x -= w
        if x < 0:
            return k
    return choices[-1][0]


def generate(seed, size=1.0, fuel=200000):
    """A program whose model run finishes within `fuel`: (Program, expect)."""
    sub = 0
    while True:
        g = Gen(seed * 1000 + sub, size)
        p = g.program()
        exp = p.expect(fuel)
        if exp is not None:
            return p, exp
        sub += 1


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--seed", type=int, default=0)
    ap.add_argument("--size", type=float, default=1.0)
    ap.add_argument("--expect", action="store_true", help="print the model's stdout and panic after the source")
    a = ap.parse_args()
    sys.setrecursionlimit(20000)
    p, (out, panic) = generate(a.seed, a.size)
    sys.stdout.write(p.src())
    if a.expect:
        print("// ---- expected stdout")
        for line in out:
            print("// " + line)
        print("// ---- panic: %s" % panic)


if __name__ == "__main__":
    main()
