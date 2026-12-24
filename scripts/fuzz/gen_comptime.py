#!/usr/bin/env python3
"""Compile-time evaluation against run time: `--gen comptime` for fuzz.py.

Takes a program from `gen.py` and makes it call some of its own int
functions while compiling, with constant arguments: as `comptime f(1, 2)`
in `main` and as a module `const` that `main` prints. Those calls run on the
MIR interpreter inside the compiler, the rest of the program on the engine
under test, and the reference model says what both must give. Only calls
the model shows are pure (they print nothing) and finish without a panic
are chosen, so each one must fold; a compile error is a finding.

    python3 scripts/fuzz/fuzz.py --coil target/release/coil --gen comptime --seeds 0:200
"""

import os
import random
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import gen  # noqa: E402


class ComptimeCall(gen.Expr):
    def __init__(self, fn, args):
        self.fn, self.args = fn, args

    def src(self):
        return "comptime %s(%s)" % (self.fn, ", ".join(a.src() for a in self.args))

    def ev(self, m, env):
        return m.prog.fns[self.fn].invoke(m, [a.ev(m, env) for a in self.args])


class ConstRef(gen.Expr):
    def __init__(self, name, value):
        self.name, self.value = name, value

    def src(self):
        return self.name

    def ev(self, m, env):
        return self.value


class ComptimeProgram(gen.Program):
    def __init__(self, base, consts, prints):
        super().__init__(base.order, prints + base.main)
        self.consts = consts  # (name, fn, args)

    def src(self):
        s = super().src()
        decl = "".join("const %s: int = %s(%s);\n" % (n, f, ", ".join(a.src() for a in args))
                       for n, f, args in self.consts)
        at = s.index("fn main() {")
        return s[:at] + decl + ("\n" if decl else "") + s[at:]


def nodes(x, seen=None):
    """Every AST node reachable from `x`."""
    seen = set() if seen is None else seen
    if id(x) in seen:
        return
    if isinstance(x, (list, tuple)):
        for y in x:
            yield from nodes(y, seen)
        return
    if not isinstance(x, (gen.Expr, gen.Stmt)):
        return
    seen.add(id(x))
    yield x
    fields = getattr(x, "__dict__", None) or {k: getattr(x, k) for k in getattr(x, "__slots__", ())}
    for v in fields.values():
        yield from nodes(v, seen)


def statically_pure(prog, fn, seen=None):
    """No path of `fn` prints: the compiler's effect summary is static, so a
    print on a branch the call never takes still makes it IO (E0134)."""
    seen = set() if seen is None else seen
    if fn in seen:
        return True
    seen.add(fn)
    for n in nodes(prog.fns[fn].body):
        # Generators and function values have an unknown effect (E0134 too), and
        # so does a trait call on an enum (#3610).
        if isinstance(n, (gen.Print, gen.Lambda, gen.CallVal, gen.FnRef, gen.ForGen, gen.ScoreE)):
            return False
        name = getattr(n, "fn", None)
        if isinstance(name, str):
            if name not in prog.fns or not statically_pure(prog, name, seen):
                return False
            if prog.fns[name].ret == gen.RES:
                return False  # #3611: a pushed local returned in `Result::Ok` counts as mutate
    return True


def pure_value(prog, fn, args, fuel=200000):
    """The call's value when the model runs it without printing or panicking."""
    m = gen.Machine(prog, fuel)
    m.depth = 0
    try:
        v = prog.fns[fn].invoke(m, args)
    except (gen.Panic, gen.OutOfFuel, gen.Unmodelled, RecursionError, gen.ReturnSignal):
        return None
    if m.out:
        return None
    return v


def generate(seed, size=1.0):
    sub = 0
    while True:
        base, _ = gen.generate(seed * 31 + sub, size)
        sub += 1
        r = random.Random(seed * 7 + sub)
        fns = [f for f in base.order if f.ret == gen.INT and f.generic is None
               and all(t == gen.INT for _, t in f.params) and statically_pure(base, f.name)]
        consts, prints = [], []
        for i in range(r.randint(1, 4)):
            if not fns:
                break
            f = r.choice(fns)
            args = [r.choice([0, 1, 2, 3, -1, 5, 7, -4, 10, 100]) for _ in f.params]
            v = pure_value(base, f.name, args)
            if v is None:
                continue
            lits = [gen.Lit(a) for a in args]
            if r.random() < 0.5:
                prints.append(gen.Print(ComptimeCall(f.name, lits), gen.INT))
            else:
                name = "CK%d" % i
                consts.append((name, f.name, lits))
                prints.append(gen.Print(ConstRef(name, v), gen.INT))
        if not prints:
            continue
        prog = ComptimeProgram(base, consts, prints)
        exp = prog.expect()
        if exp is not None:
            return prog, exp


if __name__ == "__main__":
    p, e = generate(int(sys.argv[1]) if len(sys.argv) > 1 else 0)
    print(p.src())
    print("// expect:", e)
