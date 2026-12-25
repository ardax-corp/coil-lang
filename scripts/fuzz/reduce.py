#!/usr/bin/env python3
"""Shrink a generated program that shows a finding, on its AST.

The reducer removes functions and statements, unwraps blocks and replaces
expressions with literals or with one of their own operands, keeping each
edit only when the smaller program still shows the same finding: the same
configurations disagree with the model in the same way. Because it works on
the generator's AST, the model recomputes the expected output of every
candidate, so a reduced program still carries a trustworthy expectation.
"""

import os
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import gen  # noqa: E402


def stmt_lists(node, out):
    """Every list of statements under `node` (bodies, blocks, match arms)."""
    if isinstance(node, gen.Program):
        for f in node.order:
            stmt_lists(f, out)
        out.append(node.main)
        for s in node.main:
            stmt_lists(s, out)
        return out
    for k, v in vars(node).items():
        if isinstance(v, list):
            if v and all(isinstance(x, gen.Stmt) for x in v):
                out.append(v)
                for s in v:
                    stmt_lists(s, out)
            else:
                for x in v:
                    if isinstance(x, list):  # match arm [case, names, body]
                        body = x[2]
                        if isinstance(body, list):
                            out.append(body)
                            for s in body:
                                stmt_lists(s, out)
                        elif isinstance(body, (gen.Expr, gen.Stmt)):
                            stmt_lists(body, out)
                    elif isinstance(x, (gen.Expr, gen.Stmt)):
                        stmt_lists(x, out)
        elif isinstance(v, (gen.Expr, gen.Stmt)):
            stmt_lists(v, out)
    return out


def expr_slots(node, out):
    """(get, set) pairs for every expression position under `node`."""
    if isinstance(node, gen.Program):
        for f in node.order:
            for s in f.body:
                expr_slots(s, out)
        for s in node.main:
            expr_slots(s, out)
        return out
    for k, v in list(vars(node).items()):
        if isinstance(v, gen.Expr):
            out.append((lambda n=node, k=k: getattr(n, k), lambda x, n=node, k=k: setattr(n, k, x)))
            expr_slots(v, out)
        elif isinstance(v, gen.Stmt):
            expr_slots(v, out)
        elif isinstance(v, list):
            for i, x in enumerate(v):
                if isinstance(x, gen.Expr):
                    out.append((lambda l=v, i=i: l[i], lambda y, l=v, i=i: l.__setitem__(i, y)))
                    expr_slots(x, out)
                elif isinstance(x, gen.Stmt):
                    expr_slots(x, out)
                elif isinstance(x, list):
                    body = x[2]
                    if isinstance(body, gen.Expr):
                        out.append((lambda a=x: a[2], lambda y, a=x: a.__setitem__(2, y)))
                        expr_slots(body, out)
                    elif isinstance(body, list):
                        for s in body:
                            expr_slots(s, out)
    return out


def sub_exprs(e):
    return [v for v in vars(e).values() if isinstance(v, gen.Expr)]


def rebuild(prog):
    prog.fns = {f.name: f for f in prog.order}


def reduce_program(coil, prog, exp, configs, timeout, sig, budget=600):
    """The smallest variant of `prog` found within `budget` seconds that
    still shows `sig` on `configs`: (Program, expect), or None."""
    import fuzz  # late: fuzz imports this module

    want = sorted((c, k) for c, k in sig if c in configs) if sig and isinstance(sig[0], tuple) else None
    deadline = time.time() + budget
    best_exp = [exp]

    def interesting():
        if time.time() > deadline:
            return False
        try:
            e = prog.expect()
        except Exception:
            return False
        if e is None:
            return False
        res = fuzz.check_program(coil, prog, e, configs, timeout)
        if want is None:  # a rejection: same error code
            o, v = res[configs[0]]
            ok = o.kind == "reject" and o.detail == sig[1]
        else:
            got = sorted((c, fuzz.verdict_key(v)) for c, (o, v) in res.items() if v)
            ok = got == want
        if ok:
            best_exp[0] = e
        return ok

    changed = True
    while changed and time.time() < deadline:
        changed = False
        # 1. whole functions
        for f in list(prog.order):
            prog.order.remove(f)
            rebuild(prog)
            if interesting():
                changed = True
            else:
                prog.order.insert(0, f)
                prog.order.sort(key=lambda g: int(g.name[1:]))
                rebuild(prog)
        # 2. statements, in chunks then one by one
        for lst in stmt_lists(prog, []):
            n = max(1, len(lst) // 2)
            while n >= 1:
                i = 0
                while i < len(lst):
                    chunk = lst[i:i + n]
                    del lst[i:i + n]
                    if interesting():
                        changed = True
                    else:
                        lst[i:i] = chunk
                        i += n
                n //= 2
        # 3. unwrap blocks: replace a statement with its body
        for lst in stmt_lists(prog, []):
            i = 0
            while i < len(lst):
                s = lst[i]
                bodies = []
                if isinstance(s, (gen.If, gen.IfLet, gen.IfLetPat)):
                    bodies = [s.then, s.els]
                elif isinstance(s, (gen.While, gen.ForRange, gen.ForVec)):
                    bodies = [s.body]
                elif isinstance(s, gen.MatchStmt):
                    bodies = [a[2] for a in s.arms]
                for b in bodies:
                    lst[i:i + 1] = b
                    if interesting():
                        changed = True
                        break
                    del lst[i:i + len(b)]
                    lst.insert(i, s)
                i += 1
        # 4. expressions: a literal or one of their operands
        for get, put in expr_slots(prog, []):
            e = get()
            if isinstance(e, gen.Lit) and (isinstance(e.v, bool) or abs(e.v) <= 1):
                continue
            cands = [gen.Lit(0), gen.Lit(1), gen.Lit(False)]
            if isinstance(e, gen.Lit):
                cands = [gen.Lit(0), gen.Lit(1)]
            cands += sub_exprs(e)
            for c in cands:
                put(c)
                if interesting():
                    changed = True
                    break
                put(e)
    return prog, best_exp[0]
