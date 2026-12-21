// Local, opt-in closure conversion for an already checked single-file module.
// The second compiler pass checks and packages the emitted Coil with strict AOT.
// Keep all scheduling, cancellation, ownership and draining in the Coil modules.
use parser::{
    Pratt,
    ast::{Expression as E, Output, Pattern, PatternPayload},
};
use std::collections::{HashMap, HashSet};

type Node<'a> = &'a Output<'a>;
type Types<'a> = HashMap<&'a str, &'a str>;
type Checked<T> = Result<T, String>;

fn strip<'a>(n: Node<'a>) -> Node<'a> {
    match &*n.1 {
        E::Statement(x) | E::Expr(x) | E::ExprStatement(x) => strip(x),
        _ => n,
    }
}

fn ident<'a>(n: Node<'a>) -> Option<&'a str> {
    match &*strip(n).1 {
        E::Identifier(s) => Some(s),
        _ => None,
    }
}

fn call<'a>(n: Node<'a>) -> Option<(Option<&'a str>, &'a str, &'a [Output<'a>])> {
    let E::Call { name, args } = &*strip(n).1 else {
        return None;
    };
    let args = args.as_deref().unwrap_or_default();
    match &*name.1 {
        E::Access(receiver, method) => Some((Some(ident(receiver)?), method, args)),
        E::Identifier(name) => Some((None, name, args)),
        _ => None,
    }
}

fn walk<'a>(n: Node<'a>, nodes: &mut Vec<Node<'a>>) {
    nodes.push(n);
    n.1.for_each_child(&mut |c| walk(c, nodes));
}

fn binding<'a>(n: Node<'a>) -> Option<(&'a str, Option<Node<'a>>, Node<'a>)> {
    let E::Fragment(parts) = &*strip(n).1 else {
        return None;
    };
    let [var, value] = parts.as_slice() else {
        return None;
    };
    let E::Variable(name, ty) = &*var.1 else {
        return None;
    };
    Some((name, ty.as_ref(), strip(value)))
}

#[derive(Clone, Copy)]
enum Region<'a> {
    Root,
    Scope(&'a str),
    Child,
}

#[derive(Default)]
struct Lower<'a> {
    source: &'a str,
    imports: HashSet<&'a str>,
    helpers: String,
    dispatch: String,
    serial: usize,
}

impl<'a> Lower<'a> {
    fn text(&self, n: Node<'a>) -> &'a str {
        self.source[n.0.start..n.0.end].trim()
    }

    fn lift(&mut self, lambda: Node<'a>, vars: &Types<'a>, child: bool) -> Checked<String> {
        let E::Lambda {
            args,
            captures,
            borrows,
            body,
        } = &*lambda.1
        else {
            return Err("expected an inline closure".into());
        };
        if !borrows.is_empty() {
            return Err("borrowed captures cannot leave their frame".into());
        }
        let E::Fragment(params) = &*args.1 else {
            return Err("expected parameters".into());
        };
        let region = match (child, params.as_slice()) {
            (true, []) => Region::Child,
            (false, [p]) => match &*p.1 {
                E::Argument {
                    name, ty: Some(t), ..
                } if self.text(t) == "Scope" => Region::Scope(name),
                _ => return Err("expected a Scope parameter".into()),
            },
            _ => return Err("unexpected task parameters".into()),
        };
        self.serial += 1;
        let id = self.serial;
        let mut fields = Types::new();
        let mut decl = Vec::new();
        let mut encode = format!("let __sc_p: Vec<int> = Vec::new(); __sc_p.push({id});");
        let mut decode = String::new();
        let mut at = String::from("1");
        let mut offsets = String::new();
        for &name in captures {
            let ty = *vars
                .get(name)
                .ok_or_else(|| format!("capture {name} requires an explicit type"))?;
            fields.insert(name, ty);
            decl.push(format!("{ty} {name}"));
            match ty {
                "int" => {
                    encode += &format!("__sc_p.push({name});");
                    decode += &format!("let {name} = __sc_p[{at}];");
                    at += " + 1";
                }
                "string" | "Vec<int>" => {
                    let (input, unpack, cast) = if ty == "string" {
                        encode += &format!("let __sc_b_{name} = __sc_bytes({name});");
                        (format!("__sc_b_{name}"), "__sc_text", " as int")
                    } else {
                        (name.to_owned(), "__sc_words", "")
                    };
                    encode += &format!(
                        "__sc_p.push({input}.len());
                        let __sc_i_{name} = 0;
                        while __sc_i_{name} < {input}.len() {{
                            __sc_p.push({input}[__sc_i_{name}]{cast});
                            __sc_i_{name} += 1;
                        }}"
                    );
                    decode += &format!("let {name} = {unpack}(__sc_p, {at});");
                    if captures.last() != Some(&name) {
                        offsets += &format!("let __sc_next_{name} = {at} + 1 + __sc_p[{at}];");
                    }
                    at = format!("__sc_next_{name}");
                }
                _ => return Err(format!("unsupported capture {name}: {ty}")),
            }
        }
        let code = self.block(body, fields, region)?;
        let params = decl.join(", ");
        let values = captures.join(", ");
        self.helpers +=
            &format!("\n#[inline(never)]\nfn __sc_body{id}({params}) -> int {{\n{code}\n}}\n");
        if child {
            self.helpers += &format!(
                "fn __sc_start{id}({params}) -> int {{
                {encode}
                return __sc_launch(__sc_p);
            }}\n"
            );
            self.dispatch += &format!(
                "if __sc_p[0] == {id} {{
                {offsets} {decode}
                __sc_finish(__sc_body{id}({values}));
                return;
            }}\n"
            );
        } else {
            self.helpers += &format!(
                "fn __sc_start{id}({params}) -> Result<int,int> {{
                let __sc_boundary = __sc_open();
                let __sc_value = __sc_body{id}({values});
                __sc_close(__sc_boundary);
                return Result::Ok(__sc_value);
            }}\n"
            );
        }
        Ok(format!("__sc_start{id}({values})"))
    }

    fn block(
        &mut self,
        body: Node<'a>,
        mut vars: Types<'a>,
        region: Region<'a>,
    ) -> Checked<String> {
        let E::Block(lines) = &*body.1 else {
            return Err("expected a block closure".into());
        };
        let mut handles = HashSet::new();
        let mut consumed = HashSet::new();
        let mut results = HashSet::new();
        let mut out = String::new();
        for line in lines {
            let stmt = strip(line);
            let mut target = stmt;
            if let Some((name, ty, rhs)) = binding(stmt) {
                if vars
                    .insert(name, ty.map(|t| self.text(t)).unwrap_or(""))
                    .is_some()
                {
                    return Err(format!("shadowing {name} is unsupported"));
                }
                target = rhs;
                let closure = match call(rhs) {
                    Some((None, "scope", [f]))
                        if self.imports.contains("scope") && !matches!(region, Region::Child) =>
                    {
                        results.insert(name);
                        Some((f, false))
                    }
                    Some((Some(s), "spawn", [f])) if matches!(region,Region::Scope(param) if param==s) =>
                    {
                        handles.insert(name);
                        Some((f, true))
                    }
                    _ => None,
                };
                if let Some((f, child)) = closure {
                    let expr = self.lift(f, &vars, child)?;
                    out += &format!("let {name} = {expr};\n");
                    continue;
                }
            }
            if let Some((Some(handle), "cancel", [])) = call(stmt) {
                if !handles.contains(handle) || consumed.contains(handle) {
                    return Err("invalid cancel".into());
                }
                out += &format!("__sc_stop({handle});\n");
                continue;
            }
            if let Some((None, "sleep", [ms])) = call(stmt) {
                if !matches!(region, Region::Child) || !self.imports.contains("sleep") {
                    return Err("sleep requires a child block".into());
                }
                out += &format!("if !__sc_pause({}) {{return 0;}}\n", self.text(ms));
                continue;
            }
            // Only erase TaskError when the source cannot observe its payload.
            // A handle is linear even when the hosted API permits another join.
            if let E::Return(expr) = &*stmt.1 {
                target = strip(expr);
            }
            let receiver = match &*target.1 {
                E::Call { name, .. } => match &*name.1 {
                    E::Access(receiver, "unwrap_or") => Some(receiver),
                    _ => None,
                },
                E::Match { scrutinee, arms }
                    if arms.iter().all(|a| match &a.pattern.1 {
                        Pattern::Default
                        | Pattern::Constructor {
                            enum_name: "Result",
                            variant_name: "Ok",
                            ..
                        } => true,
                        Pattern::Constructor {
                            enum_name: "Result",
                            variant_name: "Err",
                            payload: PatternPayload::Tuple(xs),
                        } => matches!(xs.as_slice(), [(_, Pattern::Wildcard)]),
                        _ => false,
                    }) =>
                {
                    Some(scrutinee)
                }
                _ => None,
            };
            let mut replacement = None;
            if let Some(expr) = receiver
                && let Some((Some(h), "join", [])) = call(expr)
            {
                if !handles.contains(h) || !consumed.insert(h) {
                    return Err(format!("invalid or repeated join of {h}"));
                }
                replacement = Some((expr, format!("__sc_take({h})")));
            }
            let mut nodes = Vec::new();
            walk(stmt, &mut nodes);
            for n in &nodes {
                if let E::Identifier(h) = &*n.1 {
                    if handles.contains(h)
                        && !replacement
                            .as_ref()
                            .is_some_and(|(r, _)| r.0.start == n.0.start)
                    {
                        return Err(format!("escaping or unsupported task handle {h}"));
                    }
                    if results.contains(h)
                        && !nodes
                            .iter()
                            .any(|p| matches!(&*p.1,E::Access(r,"unwrap_or") if r.0==n.0))
                    {
                        return Err("scope results require unwrap_or".into());
                    }
                }
                if matches!(&*n.1, E::Lambda { .. } | E::Panic(_))
                    || matches!(call(n), Some((None, "sleep" | "scope", _)))
                {
                    return Err(format!(
                        "unsupported closure or task operation at byte {}",
                        n.0.start
                    ));
                }
            }
            let mut code = self.source[line.0.start..line.0.end].to_owned();
            if let Some((n, s)) = replacement {
                code.replace_range(n.0.start - line.0.start..n.0.end - line.0.start, &s);
            }
            out += &code;
            out.push('\n');
        }
        Ok(out)
    }

    fn program(&mut self, root: Node<'a>) -> Checked<String> {
        let mut nodes = Vec::new();
        walk(root, &mut nodes);
        for n in &nodes {
            if let E::Use {
                path,
                name,
                alias: None,
                ..
            } = &*n.1
            {
                if path == &["task"] {
                    self.imports.insert(name);
                }
            }
        }
        if !self.imports.contains("scope") {
            return Ok(self.source.to_owned());
        }
        if self.source.contains("__sc_") || self.source.contains("coil_task_entry") {
            return Err("reserved scheduler symbol".into());
        }
        let E::Program(items) = &*root.1 else {
            return Err("expected program".into());
        };
        let main = items
            .iter()
            .find(|n| matches!(&*n.1, E::Function { name: "main", .. }))
            .ok_or("missing main")?;
        let E::Function {
            body: Some(body),
            returns: None,
            ..
        } = &*main.1
        else {
            return Err("expected a unit main".into());
        };
        let code = self.block(body, Types::new(), Region::Root)?;
        if self.dispatch.is_empty() {
            return Err("no supported task spawns".into());
        }
        let mut source = self.source.to_owned();
        source.replace_range(
            main.0.start..main.0.end,
            &format!("fn __sc_root() {{\n{code}\n}}\n"),
        );
        Ok(format!(
            "{}\n{source}\n{}\nfn __sc_dispatch(Vec<int> __sc_p) {{\n{}\n__sc_exit(84);\n}}\n",
            include_str!("entry.coil.in"),
            self.helpers,
            self.dispatch
        ))
    }
}

fn main() -> Checked<()> {
    let path = std::env::args()
        .nth(1)
        .ok_or("expected a checked Coil module")?;
    let source = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let tree = Pratt::default()
        .parse(&source)
        .map_err(|_| "cannot parse checked module")?;
    let mut pass = Lower {
        source: &source,
        ..Lower::default()
    };
    print!("{}", pass.program(&tree)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lower(source: &str) -> Checked<String> {
        let tree = Pratt::default().parse(source).map_err(|_| "parse")?;
        Lower {
            source,
            ..Lower::default()
        }
        .program(&tree)
    }

    #[test]
    fn no_tasks_pass_through() {
        let src = include_str!("plain.coil");
        assert_eq!(lower(src).unwrap(), src);
    }

    #[test]
    fn rejects_second_join_and_escape() {
        let src = include_str!("scope_probe.coil.in");
        for (extra, why) in [
            ("let again = fast.join().unwrap_or(0);", "repeated join"),
            ("let alias = fast;", "escaping"),
        ] {
            let input = src.replace("waiting.cancel();", extra);
            assert!(lower(&input).unwrap_err().contains(why));
        }
    }

    #[test]
    fn rejects_borrowed_captures_and_observable_task_errors() {
        let src = include_str!("scope_vector.coil.in");
        let borrowed = src.replace("use (values)", "use (mut values)");
        assert!(lower(&borrowed).unwrap_err().contains("borrowed"));
        let error = src.replace("Result::Err(_)", "Result::Err(error)");
        assert!(lower(&error).unwrap_err().contains("unsupported"));
    }
}
