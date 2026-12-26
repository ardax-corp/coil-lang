//! Typeclass and impl inference. `infer_inner` remains the dispatcher.

use std::ops::Range;

use parser::ast::{Expression, Output, TypeParam};
use reporting::{ErrorCode, Message};

use crate::typechecking::generics::{
    AssocTypeDecl, AssocTypeValue, InstanceDef, TypeClassDef, TypeClassMethodDef,
};
use crate::typechecking::ty::{Scheme, Ty, unit as unit_ty};

use super::*;

impl Checker {
    pub(super) fn infer_typeclass_decl(
        &mut self,
        name: &str,
        type_params: &[TypeParam],
        methods: &[Output],
        range: Range<usize>,
    ) -> Ty {
        // Collect associated type declarations and method defs.
        let mut assoc_types: Vec<AssocTypeDecl> = Vec::new();
        let method_defs: Vec<TypeClassMethodDef> = methods
            .iter()
            .filter_map(|m| match m.1.as_ref() {
                Expression::AssocTypeDecl {
                    name: aname,
                    type_params: assoc_params,
                } => {
                    if assoc_types.iter().any(|a| a.name == *aname) {
                        self.messages.push(Message::error(
                            ErrorCode::GenericTypeError,
                            format!("Duplicate associated type `{}` in trait `{}`", aname, name),
                            m.0.into_range(),
                        ));
                    } else {
                        let param_kinds = assoc_params
                            .iter()
                            .map(|tp| self.resolve_type_param_kind(tp))
                            .collect::<Vec<_>>();
                        assoc_types.push(AssocTypeDecl::new(
                            aname.to_string(),
                            assoc_params.iter().map(|tp| tp.name.to_string()).collect(),
                            param_kinds,
                        ));
                    }
                    None
                }
                Expression::Function {
                    docs: _,
                    name: mname,
                    body,
                    is_static,
                    ..
                } => {
                    let has_default = body.as_ref().is_some_and(
                        |b| !matches!(b.1.as_ref(), Expression::Block(v) if v.is_empty()),
                    );
                    Some(TypeClassMethodDef {
                        name: mname.to_string(),
                        has_default,
                        is_static: *is_static,
                    })
                }
                _ => None,
            })
            .collect();
        let param_names: Vec<String> = type_params.iter().map(|tp| tp.name.to_string()).collect();
        let param_kinds: Vec<Kind> = type_params
            .iter()
            .map(|tp| Kind::from(tp.kind.clone()))
            .collect();
        // Single-param classes: param bounds become direct superclasses
        // (`trait Ordered<T: Equal>` → superclasses: ["Equal"]).
        // Multi-param classes ignore param bounds for superclass
        // wiring (use `where` for those constraints later).
        let superclasses: Vec<String> = if type_params.len() == 1 {
            type_params[0]
                .bounds
                .iter()
                .filter(|b| self.marker_bound(b).is_none())
                .map(|b| (*b).to_string())
                .collect()
        } else {
            Vec::new()
        };
        // The core prelude redeclares a builtin trait to give it default
        // method bodies (`Eq::ne`, #2089): the builtin entry keeps its
        // module and superclasses, and only learns which methods default.
        let core_builtin =
            self.current_module == crate::macros::CORE_MODULE && Checker::is_builtin_class(name);
        if let Some(previous) = self.generics.typeclass(name) {
            let is_prelude = Checker::is_builtin_class(name);
            if core_builtin {
                let mut def = previous.clone();
                for m in &mut def.methods {
                    m.has_default = method_defs.iter().any(|d| d.name == m.name && d.has_default);
                }
                self.generics.typeclasses.insert(name.to_string(), def);
            } else if is_prelude && !self.builtin_name_in_scope(name) {
                // Short name was rebound (`use prelude::ops::Eq as …`);
                // allow the user trait to replace the builtin entry.
            } else {
                let mut msg = Message::error(
                    ErrorCode::GenericTypeError,
                    format!("Duplicate trait `{}`", name),
                    range.clone(),
                );
                if is_prelude && self.builtin_name_in_scope(name) {
                    msg.with_help(format!(
                        "`{}` is in the prelude; free the short name with `use {}::{} as OtherName;` before redefining, or pick a different name",
                        name,
                        previous.defined_module,
                        name
                    ));
                } else {
                    msg.with_help(format!(
                        "trait `{}` was already declared in module `{}`",
                        name, previous.defined_module
                    ));
                }
                self.messages.push(msg);
                for m in methods {
                    let _ = self.infer(m);
                }
                return unit_ty();
            }
        }
        if !core_builtin {
            let def = TypeClassDef {
                name: name.to_string(),
                defined_module: self.current_module.clone(),
                type_params: param_names,
                param_kinds: param_kinds.clone(),
                superclasses,
                assoc_types: assoc_types.clone(),
                methods: method_defs.clone(),
            };
            self.generics.typeclasses.insert(name.to_string(), def);
        }

        // Build method schemes with trait parameters in scope.
        // Applied associated types are recorded as explicit projection
        // variables and quantified with the method scheme.
        let mut param_frame = HashMap::default();
        let mut param_vars = Vec::new();
        let mut class_kinds = Vec::new();
        for (i, type_param) in type_params.iter().enumerate() {
            let var = self.counter.fresh();
            let kind = param_kinds.get(i).cloned().unwrap_or(Kind::Type);
            self.set_var_kind(var, kind.clone());
            param_frame.insert(type_param.name.to_string(), var);
            param_vars.push(var);
            class_kinds.push(kind);
        }
        self.push_type_params(param_frame);
        self.current_typeclass = Some(name.to_string());
        // ONE constraint over all class params (multi-param ready).
        let class_constraints: Vec<Constraint> = vec![Constraint {
            class: name.to_string(),
            args: param_vars.iter().map(|v| Ty::Var(*v)).collect(),
        }];
        for method in methods {
            if let Expression::Function {
                docs: _,
                name: method_name,
                type_params: method_params,
                args,
                returns,
                where_constraints,
                ..
            } = method.1.as_ref()
            {
                if *method_name == "drop" {
                    self.messages.push(Message::error(
                        ErrorCode::InvalidDrop,
                        "fn drop(self) is only allowed on inherent class impls, not traits"
                            .to_string(),
                        method.0.into_range(),
                    ));
                }
                // Method-level type params (e.g. `fn first<A>(F<A>) -> A`).
                let mut method_frame = HashMap::default();
                let mut method_vars = Vec::new();
                let mut method_kinds = Vec::new();
                for mp in method_params {
                    let var = self.counter.fresh();
                    let kind = self.resolve_type_param_kind(mp);
                    self.set_var_kind(var, kind.clone());
                    method_frame.insert(mp.name.to_string(), var);
                    method_vars.push(var);
                    method_kinds.push(kind);
                }
                let pushed_method = !method_frame.is_empty();
                if pushed_method {
                    self.push_type_params(method_frame);
                }
                let prev_assoc = self.current_assoc_projections.take();
                self.current_assoc_projections = Some(Vec::new());
                let arg_tys = self.parse_arg_list(args);
                let ret_ty = returns
                    .as_ref()
                    .map(|ret| self.parse_type_name(ret))
                    .unwrap_or_else(unit_ty);
                let assoc_projections = self.current_assoc_projections.take().unwrap_or_default();
                self.current_assoc_projections = prev_assoc;
                // `readonly A self` / `readonly T x` declare that no impl
                // mutates that parameter (#1558). The scheme keeps the plain
                // type, as a `readonly` view needs no other representation;
                // the declaration is checked against each impl's body and
                // read at call sites through the trait.
                let readonly_params = arg_tys
                    .iter()
                    .take(64)
                    .enumerate()
                    .filter(|(_, (_, ty))| matches!(apply_ty_prune(&self.subst, ty), Ty::Readonly(_)))
                    .fold(0u64, |mask, (i, _)| mask | (1 << i));
                self.trait_readonly_params.insert((name.to_string(), method_name.to_string()), readonly_params);
                let fun_ty = arg_tys.iter().rev().fold(ret_ty, |ret, (_, arg)| {
                    let arg = crate::typechecking::ty::strip_readonly(&apply_ty_prune(&self.subst, arg)).clone();
                    Ty::Fun(Box::new(arg), Box::new(ret))
                });
                // The method's own bounds (`fn third<W: Show>`) follow the
                // trait's constraint: a call passes their dictionaries after
                // the instance's, in this order (#1471). The body reports a
                // bad bound when it is inferred.
                let reported = self.messages.len();
                let mut own_constraints = Vec::new();
                for (mp, var) in method_params.iter().zip(&method_vars) {
                    for bound in &mp.bounds {
                        if let Some(c) = self.constraint_from_bound(bound, Ty::Var(*var), &method.0.into_range()) {
                            own_constraints.push(c);
                        }
                    }
                }
                for wc in where_constraints {
                    let args: Vec<Ty> = wc.args.iter().map(|a| self.parse_type_name(a)).collect();
                    own_constraints.push(Constraint {
                        class: self.canonical_trait_name(wc.class),
                        args,
                    });
                }
                self.messages.truncate(reported);
                if pushed_method {
                    self.type_params_in_scope.pop();
                }
                let mut all_bounds = param_vars.clone();
                all_bounds.extend(method_vars);
                all_bounds.extend(assoc_projections.iter().map(|p| p.var));
                let mut all_kinds = class_kinds.clone();
                all_kinds.extend(method_kinds);
                all_kinds.extend(std::iter::repeat_n(Kind::Type, assoc_projections.len()));
                let mut constraints = class_constraints.clone();
                constraints.extend(own_constraints);
                // A builtin keeps the checker's own method schemes.
                if !core_builtin {
                    self.typeclass_method_schemes.insert(
                        (name.to_string(), method_name.to_string()),
                        Scheme::poly_with_kinds_and_assoc(
                            all_bounds,
                            all_kinds,
                            constraints,
                            assoc_projections,
                            fun_ty,
                        ),
                    );
                }
            }
        }

        // Walk method bodies (ID alignment + default body typecheck).
        // The class's own constraint is active so a default can call a
        // sibling method through the same dictionary.
        let active_len = self.active_constraints.len();
        self.active_constraints.extend(class_constraints);
        // Signatures infer as functions under the bare method name; they must
        // not leave it bound (see `shield_bare_names`).
        let shield = self.shield_bare_names(methods.iter().filter_map(|m| {
            match m.1.as_ref() {
                Expression::Function { name, .. } => Some(*name),
                Expression::Method(_, body) => match body.1.as_ref() {
                    Expression::Function { name, .. } => Some(*name),
                    _ => None,
                },
                _ => None,
            }
        }));
        // The trait's own parameters are rigid in every default body, as in
        // impl methods and free generic fns: `x > 0` on a `T` would make
        // `T` an `int` while the shared body still gets a boxed `T` (#838).
        // A required method's clauses are only a template: each impl gets a
        // copy typed with its own parameter types (`inherit_trait_contracts`),
        // so a binding they make is not reported here.
        let named: Vec<(String, TyVarId)> =
            type_params.iter().map(|tp| tp.name.to_string()).zip(param_vars.iter().copied()).collect();
        let mut settled = Vec::new();
        for m in methods {
            let default = trait_method_name(m)
                .filter(|mname| method_defs.iter().any(|d| d.has_default && d.name == *mname));
            // A default body infers under its bare name, which a free fn may
            // share (`text::split` beside `Searchable::split`): record its own
            // result mode under its FQN, which codegen compiles it by.
            if default.is_some() {
                self.clear_bare_result_modes(&shield);
            }
            self.last_body_dicts.clear();
            let _ = self.infer(m);
            if let Some(mname) = default {
                let fqn = Generics::default_method_fqn(name, mname);
                self.record_trait_body_dicts(&fqn, active_len);
                if self.result_mode_fns.contains(mname) {
                    self.result_mode_fns.insert(fqn.clone());
                }
                if self.result_mode_ok_is_result.contains(mname) {
                    self.result_mode_ok_is_result.insert(fqn);
                }
                self.reject_bound_type_params(&named, &mut settled, &m.0.into_range());
            } else {
                settled.extend(
                    param_vars
                        .iter()
                        .filter(|p| !matches!(apply_ty_prune(&self.subst, &Ty::Var(**p)), Ty::Var(_))),
                );
            }
        }
        self.unshield_bare_names(shield);
        self.active_constraints.truncate(active_len);
        self.type_params_in_scope.pop();
        self.current_typeclass = None;
        unit_ty()
    }

    /// An impl method's type must match the trait's declaration with the
    /// trait's parameters set to the instance head (#1185) and the trait's
    /// associated types set to the instance's own (`Option<Item>` is
    /// `Option<int>` under `type Item = int`, #2086): a body typed against a
    /// different signature would be called through the trait's. Both sides
    /// are instantiated fresh, so method-level generics (and the projections
    /// on them) stay flexible; only a concrete clash (`-> string` for
    /// `-> int`) is reported.
    fn check_instance_method_signature(
        &mut self,
        class: &str,
        arg_tys: &[Ty],
        assoc_tys: &HashMap<String, AssocTypeValue>,
        mname: &str,
        fqn: &str,
        range: &Range<usize>,
    ) {
        let Some(decl) = self
            .typeclass_method_schemes
            .get(&(class.to_string(), mname.to_string()))
            .cloned()
        else {
            return;
        };
        let Some(have) = self.env.lookup(fqn).cloned() else {
            return;
        };
        let (want_ty, want_cs, mapping) = self.instantiate_scheme_mapped(&decl);
        let Some(head) = want_cs.iter().find(|c| c.class == class) else {
            return;
        };
        if head.args.len() != arg_tys.len() {
            return;
        }
        let mut local = self.subst.clone();
        for (param, arg) in head.args.iter().zip(arg_tys) {
            match crate::typechecking::unify::unify_with(&local, param, arg) {
                Ok(s) => local = s,
                Err(_) => return,
            }
        }
        // The trait's own projections (`Item` in `Option<Item>`) take the
        // instance's associated types. A projection on a method-level
        // parameter (`U::Item` under `fn m<U: Iterator>`) has an owner that
        // is not the instance head and stays open.
        for projection in &decl.assoc_projections {
            let Some(&fresh) = mapping.get(&projection.var) else {
                continue;
            };
            if let Some(owner) = self.declared_projection_owner(projection) {
                let owner_ty = mapping
                    .get(&owner)
                    .map(|o| apply_ty_prune(&local, &Ty::Var(*o)));
                if !owner_ty.is_some_and(|o| arg_tys.contains(&o)) {
                    continue;
                }
            }
            let Some(value) = assoc_tys.get(&projection.name) else {
                continue;
            };
            let args: Vec<Ty> = projection
                .args
                .iter()
                .map(|arg| crate::typechecking::env::substitute_vars(arg, &mapping))
                .collect();
            let concrete = self.instantiate_assoc_value(value, &args);
            match crate::typechecking::unify::unify_with(&local, &Ty::Var(fresh), &concrete) {
                Ok(s) => local = s,
                Err(_) => return,
            }
        }
        let (have_ty, _, _) = self.instantiate_scheme_mapped(&have);
        let want_ty = apply_ty_prune(&local, &want_ty);
        let mut have_ty = apply_ty_prune(&local, &have_ty);
        // A trait's zero-arg signature is its bare return type; an impl
        // fn's is `unit -> ret`.
        if !matches!(want_ty, Ty::Fun(..))
            && let Ty::Fun(arg, ret) = &have_ty
            && matches!(arg.as_ref(), Ty::Con(u) if u == crate::typechecking::ty::UNIT)
        {
            have_ty = ret.as_ref().clone();
        }
        if crate::typechecking::unify::unify_with(&local, &want_ty, &have_ty).is_ok() {
            return;
        }
        self.messages.push(Message::error(
            ErrorCode::TypeMismatch,
            format!(
                "method `{}` in instance of `{}` has type `{}`, but the trait declares `{}`",
                mname,
                class,
                self.diag_ty(&have_ty),
                self.diag_ty(&want_ty)
            ),
            range.clone(),
        ));
    }

    #[inline(never)]
    pub(super) fn infer_typeclass_impl(
        &mut self,
        class: &str,
        args: &[Output],
        type_params: &[TypeParam<'_>],
        methods: &[Output],
        range: Range<usize>,
    ) -> Ty {
        // A generic head (`impl Show for Box<T>` / `Box<T: Show>`) scopes its
        // parameters over the head and every method, like inherent
        // `impl Cell<T: Eq>`; the bounds are the instance's context.
        let head_param_names = Checker::instance_head_params(args, type_params);
        let head_type_params: Vec<TypeParam<'_>> = if type_params.is_empty() {
            head_param_names
                .iter()
                .map(|n| TypeParam {
                    name: n,
                    bounds: Vec::new(),
                    kind: parser::ast::Kind::Type,
                })
                .collect()
        } else {
            type_params.to_vec()
        };
        let pushed_head = self.push_type_params_for_type_parsing(&head_type_params);
        let head_params: Vec<(String, TyVarId)> = if pushed_head {
            let frame = self
                .type_params_in_scope
                .last()
                .expect("type-param frame just pushed");
            head_param_names
                .iter()
                .map(|n| (n.to_string(), *frame.get(*n).expect("head param registered")))
                .collect()
        } else {
            Vec::new()
        };
        let mut context: Vec<Constraint> = Vec::new();
        for tp in &head_type_params {
            let Some((_, var)) = head_params.iter().find(|(n, _)| n == tp.name) else {
                continue;
            };
            for bound in &tp.bounds {
                if let Some(c) = self.constraint_from_bound(bound, Ty::Var(*var), &range) {
                    context.push(c);
                }
            }
        }
        // Resolve instance heads (bare ctors stay `Con` for HKT).
        let arg_tys: Vec<Ty> = args.iter().map(|a| self.parse_instance_head(a)).collect();
        // Walk arg type expressions for ID alignment; cache head tys
        // so codegen FQNs match (not `Option<t0>` placeholders).
        for (a, ty) in args.iter().zip(arg_tys.iter()) {
            self.cache_forced_ty(a, ty.clone());
        }
        // Verify class exists.
        let class_def = self.generics.typeclass(class).cloned();
        if class_def.is_none() {
            let mut msg = Message::error(
                ErrorCode::GenericTypeError,
                format!("Unknown trait `{}`", class),
                range.clone(),
            );
            if class == "String" {
                msg.with_help("the `String` trait was removed: implement `Show` (`fn show(T x) -> string`)".to_string());
            }
            self.messages.push(msg);
        }
        if let Some(ref cdef) = class_def {
            self.validate_instance_head_kinds(cdef, &arg_tys, &range);
        }
        let foreign = class_def
            .as_ref()
            .map(|cdef| self.foreign_instance_args(cdef, args, &arg_tys))
            .unwrap_or_default();
        let orphaned = !foreign.is_empty();
        if orphaned {
            let instance = self.instance_signature(class, &arg_tys);
            let here = if self.current_module.is_empty() {
                "in the entry file".to_string()
            } else {
                format!("in module `{}`", self.current_module)
            };
            let foreign = self
                .diag_tys(&foreign.iter().collect::<Vec<_>>())
                .into_iter()
                .map(|t| format!("`{t}`"))
                .collect::<Vec<_>>()
                .join(", ");
            let mut msg = Message::error(
                ErrorCode::GenericTypeError,
                format!(
                    "Orphan instance `{instance}` is not allowed {here}: neither the trait `{class}` nor {foreign} is defined here"
                ),
                range.clone(),
            );
            msg.with_help(
                "define the trait in this module, or define the nominal head of every non-variable instance argument here"
                    .to_string(),
            );
            self.messages.push(msg);
        }
        let overlapping = self
            .generics
            .find_overlapping_instance(class, &arg_tys)
            .cloned();
        let existing_idx = self
            .generics
            .class_instances_at(class, &range)
            .find(|(_, inst)| inst.defined_module == self.current_module)
            .map(|(idx, _)| idx);
        // Else the stub the pre-pass registered for this very impl: not
        // another impl's of the same trait, whose head this one's would
        // then replace (#2480).
        let existing_idx = existing_idx.or_else(|| {
            let stubs = self.impl_stubs.get(&(self.current_module.clone(), class.to_string(), range.start, range.end))?;
            stubs.iter().copied().find(|&idx| {
                let inst = &self.generics.instances()[idx];
                inst.class == class && inst.defined_module == self.current_module && inst.range.start == usize::MAX
            })
        });
        let same_decl = overlapping.as_ref().is_some_and(|existing| {
            existing_idx.is_some_and(|idx| {
                let inst = &self.generics.instances()[idx];
                inst.defined_module == existing.defined_module
                    && (inst.range == existing.range || inst.range.start == usize::MAX)
            })
        });
        if let Some(existing) = overlapping.as_ref()
            && !same_decl {
                let mut msg = Message::error(
                    ErrorCode::GenericTypeError,
                    format!(
                        "Overlapping instance `{}` conflicts with existing `{}`",
                        self.instance_signature(class, &arg_tys),
                        self.instance_signature(&existing.class, &existing.args)
                    ),
                    range.clone(),
                );
                msg.with_help(format!(
                    "existing instance was declared in module `{}`",
                    existing.defined_module
                ));
                msg.push(Label::new(
                    "new instance declared here".to_string(),
                    range.clone(),
                ));
                if existing.defined_module == self.current_module {
                    msg.push(Label::new(
                        "existing overlapping instance declared here".to_string(),
                        existing.range.clone(),
                    ));
                }
                self.messages.push(msg);
            }
        // Build method_fqns, assoc_tys, and register instance.
        let mut method_fqns = HashMap::default();
        let mut method_names = Vec::new();
        let mut assoc_tys: HashMap<String, AssocTypeValue> = HashMap::default();
        let mut assoc_names: Vec<String> = Vec::new();
        let mut invalid_assoc_defs = false;

        // Pre-register a stub so recursive derived/hand-written
        // method bodies can discharge constraints against the
        // instance under construction. Assoc types are patched
        // onto the stub as they are collected (before methods
        // run), so projections stay valid during body infer.
        let args_pretty_for_fqn = Checker::instance_head_fqn_part(&arg_tys, &head_params);
        let mut stub_fqns = HashMap::default();
        for m in methods {
            let mname = match m.1.as_ref() {
                Expression::Function { name, .. } => Some(*name),
                Expression::Method(_, body) => match body.1.as_ref() {
                    Expression::Function { name, .. } => Some(*name),
                    _ => None,
                },
                _ => None,
            };
            if let Some(mname) = mname {
                stub_fqns.insert(
                    mname.to_string(),
                    format!("{}__{}__{}", class, args_pretty_for_fqn, mname),
                );
            }
        }
        let stub_idx = if let Some(idx) = existing_idx {
            Some(idx)
        } else if class_def.is_some() && !orphaned && overlapping.is_none() {
            Some(self.generics.push_instance(InstanceDef {
                class: class.to_string(),
                defined_module: self.current_module.clone(),
                range: range.clone(),
                args: arg_tys.clone(),
                method_fqns: stub_fqns,
                assoc_tys: HashMap::default(),
                context: context.clone(),
            }))
        } else {
            None
        };

        // Inside a bounded instance the trait's own dictionary is slot 0 (as
        // in a default body) and the context dictionaries follow, so
        // `self.item.show()` under `T: Show` dispatches through `__dict1`.
        // A method's own bounds (`fn third<W: Show>`) come after those. In
        // an instance with no context slot 0 still holds the instance's own
        // dictionary, which nothing in its methods dispatches through: a
        // placeholder no goal matches keeps their own bounds from 1 (#1471).
        // A trait impl in the head type's own module is part of that type,
        // as its inherent `impl` is: a derive (always expanded beside the
        // declaration) and a hand-written `impl Trait for C` there read
        // `C`'s private members, following module privacy. An impl in
        // another module stays a foreign site and still gets E0128 (#2084).
        let head_owner = args
            .first()
            .and_then(|a| self.nominal_head_from_instance_arg(a))
            .filter(|key| {
                self.generics.nominal_type_module(key) == Some(self.current_module.as_str())
            });
        let prev_impl_owner = self.impl_owner.take();
        self.impl_owner = head_owner;
        let prev_active_len = self.active_constraints.len();
        if !context.is_empty() {
            self.active_constraints.push(Constraint {
                class: class.to_string(),
                args: arg_tys.clone(),
            });
            self.active_constraints.extend(context.iter().cloned());
        } else {
            self.active_constraints.push(Constraint {
                class: OWN_DICT_PLACEHOLDER.to_string(),
                args: Vec::new(),
            });
        }
        let mut pending_signature_checks: Vec<(String, String, Range<usize>)> = Vec::new();
        for m in methods {
            match m.1.as_ref() {
                Expression::AssocTypeDef {
                    name: aname,
                    type_params: assoc_params,
                    ty,
                } => {
                    // Consume the AssocTypeDef wrapper NodeId, then the RHS.
                    let wrapper_id = self.next_walk_id(m);
                    self.cache.insert(wrapper_id, unit_ty());
                    let mut assoc_frame = HashMap::default();
                    let mut assoc_param_vars = Vec::new();
                    let mut assoc_param_kinds = Vec::new();
                    for tp in assoc_params {
                        let var = self.counter.fresh();
                        let kind = self.resolve_type_param_kind(tp);
                        self.set_var_kind(var, kind.clone());
                        assoc_frame.insert(tp.name.to_string(), var);
                        assoc_param_vars.push(var);
                        assoc_param_kinds.push(kind);
                    }
                    let pushed_assoc_params = !assoc_frame.is_empty();
                    if pushed_assoc_params {
                        self.push_type_params(assoc_frame);
                    }
                    let resolved = self.parse_type_name(ty);
                    if pushed_assoc_params {
                        let _ = self.type_params_in_scope.pop();
                    }
                    self.cache_forced_ty(ty, resolved.clone());
                    if let Some(cdef) = class_def.as_ref()
                        && let Some(decl) = cdef.assoc_type(aname)
                    {
                        if decl.params.len() != assoc_params.len() {
                            invalid_assoc_defs = true;
                            self.messages.push(Message::error(
                                ErrorCode::GenericTypeError,
                                format!(
                                    "Associated type `{}` in instance of `{}` expects {} type parameter{}, got {}",
                                    aname,
                                    class,
                                    decl.params.len(),
                                    if decl.params.len() == 1 { "" } else { "s" },
                                    assoc_params.len()
                                ),
                                m.0.into_range(),
                            ));
                        }
                        for (i, (expected, actual)) in decl
                            .param_kinds
                            .iter()
                            .zip(assoc_param_kinds.iter())
                            .enumerate()
                        {
                            if expected != actual {
                                invalid_assoc_defs = true;
                                self.messages.push(Message::error(
                                    ErrorCode::GenericTypeError,
                                    format!(
                                        "Type parameter {} of associated type `{}` has kind `{}`, expected `{}`",
                                        i + 1,
                                        aname,
                                        actual,
                                        expected
                                    ),
                                    m.0.into_range(),
                                ));
                            }
                        }
                        let rhs_kind = self.kind_of_ty(&resolved);
                        if rhs_kind != Kind::Type {
                            invalid_assoc_defs = true;
                            self.messages.push(Message::error(
                                ErrorCode::GenericTypeError,
                                format!(
                                    "Associated type `{}` in instance of `{}` must resolve to kind `*`, found `{}`",
                                    aname, class, rhs_kind
                                ),
                                ty.0.into_range(),
                            ));
                        }
                    }
                    if assoc_tys.contains_key(*aname) {
                        self.messages.push(Message::error(
                            ErrorCode::GenericTypeError,
                            format!(
                                "Duplicate associated type `{}` in instance of `{}`",
                                aname, class
                            ),
                            m.0.into_range(),
                        ));
                    } else {
                        assoc_names.push(aname.to_string());
                        let value = AssocTypeValue {
                            params: assoc_params.iter().map(|tp| tp.name.to_string()).collect(),
                            param_vars: assoc_param_vars,
                            param_kinds: assoc_param_kinds,
                            ty: resolved,
                        };
                        if let Some(idx) = stub_idx {
                            self.generics.update_instance(idx, |inst| {
                                inst.assoc_tys.insert(aname.to_string(), value.clone());
                            });
                        }
                        assoc_tys.insert(aname.to_string(), value);
                    }
                }
                _ => {
                    let maybe_fn = match m.1.as_ref() {
                        Expression::Function {
                            docs: _,
                            name,
                            type_params,
                            args,
                            returns,
                            where_constraints,
                            body,
                            is_coro,
                            is_static,
                            ..
                        } => Some((
                            *name,
                            type_params.as_slice(),
                            args,
                            returns,
                            where_constraints.as_slice(),
                            body,
                            *is_coro,
                            *is_static,
                        )),
                        Expression::Method(_, body) => match body.1.as_ref() {
                            Expression::Function {
                                docs: _,
                                name,
                                type_params,
                                args,
                                returns,
                                where_constraints,
                                body,
                                is_coro,
                                is_static,
                                ..
                            } => Some((
                                *name,
                                type_params.as_slice(),
                                args,
                                returns,
                                where_constraints.as_slice(),
                                body,
                                *is_coro,
                                *is_static,
                            )),
                            _ => None,
                        },
                        _ => None,
                    };
                    if let Some((mname, mparams, margs, returns, where_cs, body, is_coro, is_static)) =
                        maybe_fn
                    {
                        // Static-ness must match the trait declaration: a
                        // `static fn` is called as `Owner::m(..)`, an
                        // instance method on a value.
                        if let Some(decl) = class_def
                            .as_ref()
                            .and_then(|cdef| cdef.methods.iter().find(|d| d.name == mname))
                            && decl.is_static != is_static
                        {
                            let (want, have) = if decl.is_static {
                                ("static", "an instance method")
                            } else {
                                ("an instance method", "static")
                            };
                            self.messages.push(Message::error(
                                ErrorCode::GenericTypeError,
                                format!(
                                    "method `{}` in instance of `{}` must be {} (the trait declares it {}), but it is {}",
                                    mname, class, want, want, have
                                ),
                                m.0.into_range(),
                            ));
                        }
                        // A call through the trait passes the dictionaries
                        // of the trait method's own bounds and no others:
                        // one the instance method adds has none (#2007).
                        let own_bounds: Vec<(&str, &str)> =
                            mparams
                                .iter()
                                .flat_map(|p| p.bounds.iter().map(move |b| (p.name, *b)))
                                .filter(|(_, b)| self.marker_bound(b).is_none())
                                .collect();
                        if let Some(scheme) = self.typeclass_method_scheme(class, mname)
                            && own_bounds.len() > scheme.constraints.len().saturating_sub(1)
                        {
                            let (param, bound) = own_bounds[scheme.constraints.len().saturating_sub(1)];
                            let mut msg = Message::error(
                                ErrorCode::GenericTypeError,
                                format!(
                                    "method `{mname}` in instance of `{class}` adds the bound `{param}: {bound}`, which the trait method does not declare"
                                ),
                                m.0.into_range(),
                            );
                            msg.with_help(format!(
                                "a call through `{class}` has no `{bound}` to pass: bound the instance's type parameter instead (as in `impl {class} for Vec<T: {bound}>`), or declare the bound on the trait method"
                            ));
                            self.messages.push(msg);
                        }
                        let fqn = format!("{}__{}__{}", class, args_pretty_for_fqn, mname);
                        method_names.push(mname.to_string());
                        method_fqns.insert(mname.to_string(), fqn.clone());
                        // Inferred under the bare name, which another instance
                        // or a free fn may share: clear it, keep this method's
                        // scheme / flags under its FQN, then restore.
                        let shield = self.shield_bare_names([mname]);
                        self.clear_bare_result_modes(&shield);
                        let outer_method = self.current_instance_method.replace(mname.to_string());
                        self.last_body_dicts.clear();
                        self.infer_function(super::infer_fn::InferFunctionArgs {
                            name: mname,
                            type_params: mparams,
                            args: margs,
                            returns: returns.as_ref(),
                            where_constraints: where_cs,
                            body: body.as_ref(),
                            range: &m.0.into_range(),
                            self_ty: None,
                            is_coro,
                            method_owner: None,
                            impl_params: &[],
                            is_static_method: false,
                            contracts: super::infer_fn::decl_contracts(m),
                        });
                        self.current_instance_method = outer_method;
                        self.record_instance_method_under_fqn(mname, &fqn);
                        self.record_trait_body_dicts(&fqn, prev_active_len);
                        // Checked once every `type X = ...` of the impl is
                        // collected, whichever side of the method it is on.
                        pending_signature_checks.push((mname.to_string(), fqn.clone(), m.0.into_range()));
                        self.unshield_bare_names(shield);
                    } else {
                        let _ = self.infer(m);
                    }
                }
            }
        }
        for (mname, fqn, range) in pending_signature_checks {
            self.check_instance_method_signature(class, &arg_tys, &assoc_tys, &mname, &fqn, &range);
        }
        self.active_constraints.truncate(prev_active_len);
        self.impl_owner = prev_impl_owner;
        let mut invalid_instance =
            class_def.is_none() || orphaned || (overlapping.is_some() && !same_decl);
        if let Some(class_def) = class_def.as_ref() {
            // Superclass instances must already exist for the same args.
            // `impl Ordered<int>` requires `Equal<int>`, transitively.
            let mut missing_supers = Vec::new();
            let mut seen_super = HashSet::default();
            let mut stack: Vec<String> = class_def.superclasses.clone();
            while let Some(super_name) = stack.pop() {
                if !seen_super.insert(super_name.clone()) {
                    continue;
                }
                // A generic instance's superclass instance is generic too
                // (`Lt for Box<T: …>` beside `Ord for Box<T: …>`).
                if self.generics.find_instance(&super_name, &arg_tys).is_none()
                    && self
                        .generics
                        .find_generic_instance(&super_name, &arg_tys)
                        .is_none()
                {
                    missing_supers.push(super_name.clone());
                }
                if let Some(super_def) = self.generics.typeclass(&super_name) {
                    stack.extend(super_def.superclasses.iter().cloned());
                }
            }
            for super_name in &missing_supers {
                let args_pretty = self.diag_tys(&arg_tys.iter().collect::<Vec<_>>()).join(", ");
                self.messages.push(Message::error(
                    ErrorCode::GenericTypeError,
                    format!(
                        "Instance of `{}` for `{}` requires superclass instance `{}<{}>`",
                        class, args_pretty, super_name, args_pretty
                    ),
                    range.clone(),
                ));
            }
            let unknown_methods = Generics::unknown_instance_methods(
                class_def,
                method_names.iter().map(|name| name.as_str()),
            );
            for method in &unknown_methods {
                self.messages.push(Message::error(
                    ErrorCode::GenericTypeError,
                    format!("Unknown method `{}` in instance of `{}`", method, class),
                    range.clone(),
                ));
            }
            let unknown_assoc =
                Generics::unknown_assoc_types(class_def, assoc_names.iter().map(|n| n.as_str()));
            for aname in &unknown_assoc {
                self.messages.push(Message::error(
                    ErrorCode::GenericTypeError,
                    format!(
                        "Unknown associated type `{}` in instance of `{}`",
                        aname, class
                    ),
                    range.clone(),
                ));
            }
            let missing_assoc = Generics::missing_assoc_types(class_def, &assoc_tys);
            if !missing_assoc.is_empty() {
                let names = missing_assoc
                    .iter()
                    .map(|n| format!("`{}`", n))
                    .collect::<Vec<_>>()
                    .join(", ");
                let noun = if missing_assoc.len() == 1 {
                    "associated type"
                } else {
                    "associated types"
                };
                self.messages.push(Message::error(
                    ErrorCode::GenericTypeError,
                    format!(
                        "Instance of `{}` for `{}` is missing {} {}",
                        class,
                        self.diag_tys(&arg_tys.iter().collect::<Vec<_>>()).join(", "),
                        noun,
                        names
                    ),
                    range.clone(),
                ));
            }
            Generics::fill_default_method_fqns(class_def, &mut method_fqns);
            let missing_methods = Generics::missing_required_methods(class_def, &method_fqns);
            if !missing_methods.is_empty() {
                let methods = missing_methods
                    .iter()
                    .map(|method| format!("`{}`", method))
                    .collect::<Vec<_>>()
                    .join(", ");
                let noun = if missing_methods.len() == 1 {
                    "method"
                } else {
                    "methods"
                };
                self.messages.push(Message::error(
                    ErrorCode::GenericTypeError,
                    format!(
                        "Instance of `{}` for `{}` is missing {} {}",
                        class,
                        self.diag_tys(&arg_tys.iter().collect::<Vec<_>>()).join(", "),
                        noun,
                        methods
                    ),
                    range.clone(),
                ));
            }
            invalid_instance |= !unknown_methods.is_empty()
                || !missing_methods.is_empty()
                || !missing_supers.is_empty()
                || !unknown_assoc.is_empty()
                || !missing_assoc.is_empty()
                || invalid_assoc_defs;
        }
        // Finalize the stub (or push a fresh instance when no stub).
        // Omitted defaulted methods have been filled with class-default FQNs.
        // Never `remove(idx)` — that shifts later instance indices; clear
        // the stub in place when invalid instead.
        if let Some(idx) = stub_idx {
            if invalid_instance {
                self.generics.update_instance(idx, |inst| {
                    inst.method_fqns.clear();
                    inst.assoc_tys.clear();
                    inst.args.clear();
                    inst.class.clear();
                });
            } else {
                // A goal met before this body was checked freshened the
                // earlier registration's head variables (#1670).
                let (mut was, mut now) = (Vec::new(), Vec::new());
                for a in &self.generics.instances()[idx].args {
                    a.collect_vars(&mut was);
                }
                for a in &arg_tys {
                    a.collect_vars(&mut now);
                }
                if was.len() == now.len() {
                    self.param_reqs.alias(&was, &now);
                }
                self.generics.update_instance(idx, |inst| {
                    inst.method_fqns = method_fqns;
                    inst.assoc_tys = assoc_tys;
                    inst.args = arg_tys.clone();
                    inst.range = range.clone();
                    inst.context = context.clone();
                });
            }
        } else if !invalid_instance {
            self.generics.push_instance(InstanceDef {
                class: class.to_string(),
                defined_module: self.current_module.clone(),
                range: range.clone(),
                args: arg_tys,
                method_fqns,
                assoc_tys,
                context,
            });
        }
        self.pop_type_params_for_type_parsing(pushed_head);
        unit_ty()
    }

    /// `impl Show<Foo> { … }` names a trait where an inherent impl names a
    /// type: trait instances are written `impl Show for Foo`. A type of the
    /// same name wins (`class Show` may have an inherent impl).
    fn reject_impl_on_trait(
        &mut self,
        owner: &str,
        type_params: &[parser::ast::TypeParam<'_>],
        range: &Range<usize>,
    ) -> bool {
        let owner_key = self.qualify_module_name(owner);
        if self.classes.contains_key(&owner_key)
            || self.enums.contains_key(&owner_key)
            || self.generics.typeclass(self.impl_trait_key(owner)).is_none()
        {
            return false;
        }
        let fix = match type_params {
            [] => format!("impl {} for Type", owner),
            [head] => format!("impl {} for {}", owner, head.name),
            [head, rest @ ..] => {
                let rest: Vec<&str> = rest.iter().map(|tp| tp.name).collect();
                format!("impl {}<{}> for {}", owner, rest.join(", "), head.name)
            }
        };
        let mut msg = Message::error(
            ErrorCode::GenericTypeError,
            format!("`{}` is a trait; trait instances are written `impl Trait for Type`", owner),
            range.clone(),
        );
        msg.with_help(format!("write `{}`", fix));
        self.messages.push(msg);
        true
    }

    /// `impl Cell<int> { … }`: the `<…>` of an inherent impl declares type
    /// parameters, so a name that is already a type is a mistake rather
    /// than a parameter shadowing it.
    fn reject_concrete_impl_param(
        &mut self,
        owner: &str,
        type_params: &[parser::ast::TypeParam<'_>],
        range: &Range<usize>,
    ) -> bool {
        let Some(tp) = type_params.iter().find(|tp| {
            let key = self.qualify_module_name(tp.name);
            crate::typechecking::ty::is_builtin_scalar(tp.name)
                || tp.name == "void"
                || self.classes.contains_key(&key)
                || self.enums.contains_key(&key)
        }) else {
            return false;
        };
        let params: Vec<String> = (0..type_params.len())
            .map(|i| if type_params.len() == 1 { "T".to_string() } else { format!("T{}", i + 1) })
            .collect();
        let mut msg = Message::error(
            ErrorCode::GenericTypeError,
            format!(
                "`{}` is a type; the `<…>` of an inherent `impl {}` declares type parameters",
                tp.name, owner
            ),
            range.clone(),
        );
        msg.with_help(format!("write `impl {}<{}>`", owner, params.join(", ")));
        self.messages.push(msg);
        true
    }

    #[inline(never)]
    pub(super) fn infer_impl(
        &mut self,
        what: &str,
        owner: &str,
        type_params: &[parser::ast::TypeParam<'_>],
        methods: &[Output],
        range: &Range<usize>,
    ) {
        if self.reject_impl_on_trait(owner, type_params, range)
            || self.reject_concrete_impl_param(owner, type_params, range)
        {
            return;
        }
        if Self::is_lang_enum_key(owner) && self.current_module != crate::macros::CORE_MODULE {
            let mut msg = Message::error(
                ErrorCode::GenericTypeError,
                format!("Cannot add inherent methods to the prelude enum `{owner}`"),
                range.clone(),
            );
            msg.with_help(format!(
                "`{owner}`'s methods live in the core prelude; declare a trait and implement it for `{owner}` instead"
            ));
            self.messages.push(msg);
            return;
        }
        let pushed = self.push_type_params_for_type_parsing(type_params);
        let owner_key = self.qualify_module_name(owner);

        let owner_ty = if type_params.is_empty() {
            Ty::Con(owner_key.clone())
        } else {
            let frame = self
                .type_params_in_scope
                .last()
                .expect("type-param frame just pushed");
            let args: Vec<Ty> = type_params
                .iter()
                .map(|tp| Ty::Var(*frame.get(tp.name).expect("type param registered in frame")))
                .collect();
            Ty::App(Box::new(Ty::Con(owner_key.clone())), args)
        };

        let param_vars: Vec<TyVarId> = if pushed {
            let frame = self
                .type_params_in_scope
                .last()
                .expect("type-param frame just pushed");
            type_params
                .iter()
                .map(|tp| *frame.get(tp.name).expect("type param registered in frame"))
                .collect()
        } else {
            Vec::new()
        };

        // An earlier `impl` on an enum already left a field-less class entry.
        let owner_is_enum = self.enums.contains_key(&owner_key);
        let owner_is_class = !owner_is_enum && self.classes.contains_key(&owner_key);
        if !self.classes.contains_key(&owner_key) {
            self.classes.insert(owner_key.clone(), Vec::new());
            self.env
                .insert_top(owner_key.clone(), Scheme::mono(Ty::Con(owner_key.clone())));
        }

        // `impl Foo<T: Eq + Hash>` bounds apply to every method body and to
        // the poly scheme / dictionary arity at call sites.
        let mut impl_constraints: Vec<Constraint> = Vec::new();
        if pushed {
            let bound_vars: Vec<(String, TyVarId)> = {
                let frame = self
                    .type_params_in_scope
                    .last()
                    .expect("type-param frame just pushed");
                type_params
                    .iter()
                    .map(|tp| {
                        (
                            tp.name.to_string(),
                            *frame.get(tp.name).expect("type param registered in frame"),
                        )
                    })
                    .collect()
            };
            // The class's own bounds (`class Sorted<T: Ord>`) hold on every
            // inherent impl of it, its i-th parameter being the impl's i-th;
            // they come first in the dictionary order, and a bound the impl
            // restates is not taken twice (#2085).
            let args: Vec<Ty> = bound_vars.iter().map(|(_, var)| Ty::Var(*var)).collect();
            impl_constraints = self.class_param_bounds_at(&owner_key, &args);
            for (tp, (_name, var)) in type_params.iter().zip(bound_vars.iter()) {
                for bound in &tp.bounds {
                    if let Some(constraint) =
                        self.constraint_from_bound(bound, Ty::Var(*var), range)
                        && !impl_constraints.contains(&constraint)
                    {
                        impl_constraints.push(constraint);
                    }
                }
            }
        }
        let prev_constraints_len = self.active_constraints.len();
        self.active_constraints
            .extend(impl_constraints.iter().cloned());

        let prev_impl_owner = self.impl_owner.replace(owner_key.clone());
        let mut reported_params: Vec<TyVarId> = Vec::new();
        // Register method schemes on the outer env (not a temporary frame).
        // Call-site dict emission looks them up by `Owner::method` FQN;
        // a push/pop around the loop used to drop those schemes.

        for method in methods {
            if let Expression::Method(vis, body) = method.1.as_ref() {
                if let Expression::Function {
                    docs: _,
                    name,
                    type_params: method_type_params,
                    is_coro,
                    is_static,
                    args,
                    returns,
                    where_constraints,
                    body: func_body,
                    ..
                } = body.1.as_ref()
                {
                    // A `... xs` template is checked per instance (#1754);
                    // its signature stub stands until it is dropped.
                    if self.is_variadic_template(&format!("{owner_key}::{name}")) {
                        continue;
                    }
                    if *name == "drop" {
                        self.check_drop_decl(
                            what,
                            &owner_key,
                            if owner_is_enum {
                                super::checker::DropOwner::Enum
                            } else if owner_is_class {
                                super::checker::DropOwner::Class
                            } else {
                                super::checker::DropOwner::Other
                            },
                            *is_static,
                            args,
                            &method.0.into_range(),
                        );
                    }
                    // An inherent method's receiver is implicit: a `Node self`
                    // parameter is a second argument shadowing it (#1324).
                    if !*is_static
                        && what.is_empty()
                        && let Expression::Fragment(params) = args.1.as_ref()
                        && let Some(first) = params.first()
                        && matches!(first.1.as_ref(), Expression::Argument { name: "self", .. })
                    {
                        let mut msg = Message::error(
                            ErrorCode::VariableRedeclaration,
                            format!("`{name}` declares a `self` parameter, but an inherent method's receiver is implicit"),
                            first.0.into_range(),
                        );
                        msg.with_help(format!(
                            "drop this parameter and use `self` (a `{owner}`) in the body; only trait methods spell out `T self`"
                        ));
                        self.messages.push(msg);
                    }
                    let self_ty = if *is_static { None } else { Some(&owner_ty) };
                    // Impl type params stay in the outer impl frame so `self`
                    // and method annotations share the same variables; the
                    // method's own `<U: Bound>` params get their own frame and
                    // active bounds. A generic method infers as a poly
                    // function under its bare name: shield that name.
                    let shield = (!method_type_params.is_empty())
                        .then(|| self.shield_bare_names([*name]));
                    let fun_ty = self.infer_function(super::infer_fn::InferFunctionArgs {
                        name,
                        type_params: method_type_params,
                        args,
                        returns: returns.as_ref(),
                        where_constraints,
                        body: func_body.as_ref(),
                        range: &method.0.into_range(),
                        self_ty,
                        is_coro: *is_coro,
                        method_owner: Some(&owner_key),
                        impl_params: type_params,
                        is_static_method: *is_static,
                        contracts: super::infer_fn::decl_contracts(method),
                    });
                    // The impl's own parameters are rigid in every method.
                    let named: Vec<(String, TyVarId)> =
                        type_params.iter().map(|tp| tp.name.to_string()).zip(param_vars.iter().copied()).collect();
                    self.reject_bound_type_params(&named, &mut reported_params, &method.0.into_range());
                    // Method-level vars / bounds come after the impl's (the
                    // body's `__dict{i}` order: impl bounds were active first).
                    let (method_vars, method_constraints) = match shield {
                        Some(shield) => {
                            let own = self
                                .env
                                .lookup(name)
                                .map(|s| (s.bounds.clone(), s.constraints.clone()))
                                .unwrap_or_default();
                            self.unshield_bare_names(shield);
                            own
                        }
                        None => (Vec::new(), Vec::new()),
                    };
                    if *name == "drop" {
                        let mut ret = apply_ty(&self.subst, &fun_ty);
                        while let Ty::Fun(_, r) = ret {
                            ret = *r;
                        }
                        match &ret {
                            Ty::Con(n) if n == "unit" => {}
                            Ty::Var(_) => {
                                self.unify(
                                    &ret,
                                    &unit_ty(),
                                    &method.0.into_range(),
                                    "drop return type",
                                );
                            }
                            _ => {
                                self.messages.push(Message::error(
                                    ErrorCode::InvalidDrop,
                                    "fn drop(self) must return unit".to_string(),
                                    method.0.into_range(),
                                ));
                            }
                        }
                    }
                    // Method calls resolve as `Owner::method`, the key
                    // `infer_function` records the signature under (self is
                    // never named).
                    let fqn = format!("{}::{}", owner_key, name);
                    let mut all_vars = param_vars.clone();
                    all_vars.extend(method_vars);
                    let mut all_constraints = impl_constraints.clone();
                    all_constraints.extend(method_constraints);
                    let scheme = if all_vars.is_empty() {
                        Scheme::mono(fun_ty.clone())
                    } else {
                        Scheme::poly(all_vars, all_constraints.clone(), fun_ty.clone())
                    };
                    // Env lookup feeds `plan_call_site_dicts` at method CALL.
                    self.env.insert_top(fqn.clone(), scheme.clone());
                    if !all_constraints.is_empty() {
                        let dict_n = all_constraints.len();
                        // Bare name: method compile looks up dict arity by
                        // the function's short name; FQN: call sites / env.
                        self.fn_dict_arity.insert((*name).to_string(), dict_n);
                        self.fn_dict_arity.insert(fqn.clone(), dict_n);
                        self.generic_fns.insert((*name).to_string());
                        self.generic_fns.insert(fqn.clone());
                        self.generics.generic_fns.insert((*name).to_string());
                        self.generics.generic_fns.insert(fqn.clone());
                    } else {
                        // No dictionaries: recorded under the FQN so that
                        // a bounded sibling's bare key (`SharedBuffer::new`
                        // beside `Shared::new`) is not read for this one.
                        self.fn_dict_arity.insert(fqn.clone(), 0);
                    }
                    // Arity overloads keyed by FQN — user-arg count only
                    // (`self` is packed separately at CALL sites).
                    let has_rest = self.fn_has_rest.get(&fqn).copied().unwrap_or(false);
                    let param_names = self.fn_param_names.get(&fqn).cloned().unwrap_or_default();
                    let fixed_arity = if has_rest {
                        param_names.len().saturating_sub(1)
                    } else {
                        param_names.len()
                    };
                    // Codegen looks up overload_decl_at on the Function span.
                    // Method.0 includes a leading pub, so using it misses and
                    // every overload falls back to id 0 (wrong selected body).
                    let fn_range = body.0.into_range();
                    let method_range = method.0.into_range();
                    self.register_overload_candidate(
                        &fqn,
                        OverloadCandidate {
                            id: 0,
                            fixed_arity,
                            is_rest: has_rest,
                            scheme: scheme.clone(),
                            param_names,
                        },
                        &fn_range,
                    );
                    // Alias the Method wrapper span (docs/attrs/pub) so a
                    // walker that still keys off method.0 hits the same id.
                    if let Some(id) = self
                        .overload_decl_by_span
                        .get(&(fn_range.start, fn_range.end))
                        .copied()
                    {
                        self.overload_decl_by_span
                            .insert((method_range.start, method_range.end), id);
                    }
                    if *is_static {
                        self.static_methods
                            .entry(owner_key.clone())
                            .or_default()
                            .insert(name.to_string());
                    }
                    // A forward call instantiated the stub's parameters.
                    if let Some((_, stub)) = self.methods.get(&owner_key).and_then(|m| m.get(*name)) {
                        let stub = stub.clone();
                        self.param_reqs.alias_scheme(&stub, &scheme);
                    }
                    self.methods
                        .entry(owner_key.clone())
                        .or_default()
                        .insert(name.to_string(), (*vis, scheme));
                } else {
                    self.messages.push(Message::error(
                        ErrorCode::GenericTypeError,
                        "Method body must be a function".to_string(),
                        method.0.into_range(),
                    ));
                }
            }
        }

        self.impl_owner = prev_impl_owner;
        self.active_constraints.truncate(prev_constraints_len);
        self.pop_type_params_for_type_parsing(pushed);
        let _ = range;
    }
}

/// The name of a trait item that declares a method.
fn trait_method_name<'a>(item: &'a Output<'a>) -> Option<&'a str> {
    match item.1.as_ref() {
        Expression::Function { name, .. } => Some(name),
        Expression::Method(_, body) => trait_method_name(body),
        _ => None,
    }
}
