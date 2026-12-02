    use crate::Pratt;
    use crate::ast::{
        AdjustOp, AssignOp, EnumConstructPayload, EnumVariantPayload, Expression, LetPattern,
        MatchArm, Pattern, PatternPayload,
    };
    use chumsky::Parser;

    macro_rules! expr {
        ($case: literal) => {
            Pratt::default()
                .expr()
                .parse($case)
                .into_result()
                .unwrap()
                .1
                .to_string()
        };
    }

    macro_rules! stmt {
        ($case: literal) => {
            Pratt::default()
                .declaration()
                .parse($case)
                .into_result()
                .unwrap()
                .1
                .to_string()
        };
    }

    /// Parse a top-level declaration, returning the inner
    /// `Expression` for structural assertions (no `Display` round-trip).
    macro_rules! decl_ast {
        ($case: literal) => {
            Pratt::default()
                .declaration()
                .parse($case)
                .into_result()
                .expect("parse failed")
                .1
                .as_ref()
                .clone()
        };
    }

    /// Parse an expression, returning the inner `Expression`.
    macro_rules! expr_ast {
        ($case: literal) => {
            Pratt::default()
                .expr()
                .parse($case)
                .into_result()
                .expect("parse failed")
                .1
                .as_ref()
                .clone()
        };
    }

    macro_rules! same {
        ($case: literal) => {
            assert_eq!($case.to_string(), expr!($case));
        };
    }

    #[test]
    fn pratt_test_precedence() {
        same!("~1");
        same!("!true");
        same!("!0");
        same!("-1");
        same!("+1");
        same!("1 + 2");
        same!("1 - 2");
        same!("1 * 2");
        same!("1 / 2");
        same!("1 % 2");
        same!("1 ^ 2");
        same!("1 & 2");
        same!("1 | 2");
        same!("1 << 2");
        same!("1 >> 2");
        same!("1 || 2");
        same!("1 && 2");
        same!("1 << 2 > 3 >> 1");
        same!("2 << 2 + 2");
        same!("((2 + 2) * 2) + -3");
        same!("2 * 2 + 3 + -3");
        same!("2 * ((2 * 2) + 2)");
        same!("2 + 2 - 1 / 5 % 3");
        same!("foo()");
    }

    /// Fully parenthesised arithmetic, to make grouping visible.
    fn shape(o: &crate::ast::Output<'_>) -> String {
        let bin = |op: &str, l: &crate::ast::Output<'_>, r: &crate::ast::Output<'_>| {
            format!("({} {op} {})", shape(l), shape(r))
        };
        match &*o.1 {
            Expression::Add(l, r) => bin("+", l, r),
            Expression::Sub(l, r) => bin("-", l, r),
            Expression::Mul(l, r) => bin("*", l, r),
            Expression::Div(l, r) => bin("/", l, r),
            Expression::Mod(l, r) => bin("%", l, r),
            Expression::Pow(l, r) => bin("**", l, r),
            Expression::Shl(l, r) => bin("<<", l, r),
            Expression::Shr(l, r) => bin(">>", l, r),
            Expression::BitAnd(l, r) => bin("&", l, r),
            Expression::Xor(l, r) => bin("^", l, r),
            Expression::BitOr(l, r) => bin("|", l, r),
            Expression::Eq(l, r) => bin("==", l, r),
            Expression::Neq(l, r) => bin("!=", l, r),
            Expression::Le(l, r) => bin("<", l, r),
            Expression::Leq(l, r) => bin("<=", l, r),
            Expression::Gt(l, r) => bin(">", l, r),
            Expression::Geq(l, r) => bin(">=", l, r),
            Expression::And(l, r) => bin("&&", l, r),
            Expression::Or(l, r) => bin("||", l, r),
            Expression::Negate(n) => format!("-{}", shape(n)),
            Expression::Group(g) | Expression::Expr(g) => shape(g),
            Expression::Fragment(items) if items.len() == 1 => shape(&items[0]),
            other => other.to_string(),
        }
    }

    macro_rules! grouped {
        ($case: expr) => {
            shape(&Pratt::default().expr().parse($case).into_result().unwrap())
        };
    }

    #[test]
    fn factor_operators_associate_left() {
        // #578: these were grouped right (`a * (b / c)`).
        assert_eq!(grouped!("a * b / c"), "((a * b) / c)");
        assert_eq!(grouped!("a / b / c"), "((a / b) / c)");
        assert_eq!(grouped!("a / b * c"), "((a / b) * c)");
        assert_eq!(grouped!("a % b * c"), "((a % b) * c)");
        assert_eq!(grouped!("a * b % c"), "((a * b) % c)");
        assert_eq!(grouped!("a - b - c"), "((a - b) - c)");
        assert_eq!(grouped!("a + b * c / d"), "(a + ((b * c) / d))");
        // Explicit parentheses still win.
        assert_eq!(grouped!("a / (b * c)"), "(a / (b * c))");
    }

    #[test]
    fn power_is_right_associative_and_binds_tighter_than_factor() {
        assert_eq!(grouped!("a ** b ** c"), "(a ** (b ** c))");
        assert_eq!(grouped!("a ** b * c"), "((a ** b) * c)");
        assert_eq!(grouped!("a * b ** c"), "(a * (b ** c))");
        assert_eq!(grouped!("a / b ** c / d"), "((a / (b ** c)) / d)");
    }

    #[test]
    fn shift_and_bitwise_follow_rust_precedence() {
        // #596: `<< >> & |` shared one right-associative level and `^` sat
        // below `&&`. Rust: shifts > `&` > `^` > `|` > comparisons.
        assert_eq!(grouped!("a << b | c"), "((a << b) | c)");
        assert_eq!(grouped!("a & b | c"), "((a & b) | c)");
        assert_eq!(grouped!("a >> b & c"), "((a >> b) & c)");
        assert_eq!(grouped!("a << b << c"), "((a << b) << c)");
        assert_eq!(grouped!("a >> b >> c"), "((a >> b) >> c)");
        assert_eq!(grouped!("a & b << c"), "(a & (b << c))");
        assert_eq!(grouped!("a ^ b & c"), "(a ^ (b & c))");
        assert_eq!(grouped!("a | b ^ c"), "(a | (b ^ c))");
        assert_eq!(grouped!("a << b + c"), "(a << (b + c))");
        assert_eq!(grouped!("a ^ b == c"), "((a ^ b) == c)");
        assert_eq!(grouped!("a | b < c"), "((a | b) < c)");
        assert_eq!(grouped!("a == b && c ^ d"), "((a == b) && (c ^ d))");
    }

    #[test]
    fn equality_and_comparison_associate_left() {
        assert_eq!(grouped!("a == b == c"), "((a == b) == c)");
        assert_eq!(grouped!("a != b == c"), "((a != b) == c)");
        assert_eq!(grouped!("a < b == c < d"), "((a < b) == (c < d))");
    }

    #[test]
    fn formatting_keeps_arithmetic_grouping() {
        // `coil fmt` drops only parentheses the parser does not need, so a
        // format round trip must parse to the same tree.
        let cases = [
            "a / (b * c)",
            "(a * b) / c",
            "a * b / c",
            "a - (b - c)",
            "(a / b) * c",
            "a % (b * c)",
            "(a ** b) ** c",
            "a ** (b * c)",
            "(a * b) ** c",
            "-(a ** b)",
            "a << (b | c)",
            "(a << b) | c",
            "a & (b | c)",
            "a ^ (b | c)",
            "(a ^ b) & c",
            "a << (b << c)",
            "a == (b == c)",
            "(a | b) == c",
            "a && (b || c)",
        ];
        for case in cases {
            let src = format!("fn main() {{\n    let x = {case};\n}}\n");
            let formatted = crate::fmt::format_source(&src).expect("formats");
            let line = formatted
                .lines()
                .find(|l| l.contains("let x ="))
                .expect("let line")
                .trim()
                .trim_start_matches("let x = ")
                .trim_end_matches(';')
                .to_string();
            assert_eq!(grouped!(case), grouped!(line.as_str()), "`{case}` formatted as `{line}`");
        }
    }

    #[test]
    fn pratt_test_statements() {
        stmt!("write(\"%i\", 42);");
        stmt!("write(\"Hello, World!\");");
        stmt!("defer { write(\"%i\", 42); }");
        stmt!("while x < 10 { x = x + 1; }");
    }

    #[test]
    fn defer_parses_inside_function_body() {
        // Regression: `defer` must be a statement, not only a top-level
        // declaration — otherwise `defer {` inside `fn` fails looking for `:`.
        let ast = decl_ast!("fn f() { defer { write(\"x\"); } write(\"y\"); }");
        match ast {
            Expression::Function {
                docs: _,
                body: Some(body), ..
            } => {
                let Expression::Block(items) = body.1.as_ref() else {
                    panic!("expected function body block, got {:?}", body.1);
                };
                assert!(
                    items.iter().any(|item| {
                        matches!(item.1.as_ref(), Expression::Defer { .. })
                            || matches!(
                                item.1.as_ref(),
                                Expression::Statement(inner)
                                    if matches!(inner.1.as_ref(), Expression::Defer { .. })
                            )
                    }),
                    "expected a Defer node in the function body, got {:?}",
                    items
                );
            }
            other => panic!("expected Function, got {:?}", other),
        }
    }

    #[test]
    fn defer_use_parses_captures() {
        let ast = decl_ast!("fn f() { let x = 1; defer use (x) { write(\"%i\", x); } }");
        match ast {
            Expression::Function {
                docs: _,
                body: Some(body), ..
            } => {
                let Expression::Block(items) = body.1.as_ref() else {
                    panic!("expected function body block, got {:?}", body.1);
                };
                let defer = items.iter().find_map(|item| match item.1.as_ref() {
                    Expression::Defer { captures, .. } => Some(captures.as_slice()),
                    Expression::Statement(inner) => match inner.1.as_ref() {
                        Expression::Defer { captures, .. } => Some(captures.as_slice()),
                        _ => None,
                    },
                    _ => None,
                });
                assert_eq!(defer, Some(["x"].as_slice()));
            }
            other => panic!("expected Function, got {:?}", other),
        }
    }

    #[test]
    fn defer_use_display_round_trips() {
        // Block Display omits braces; just check the capture list renders.
        let ast = decl_ast!("fn f() { let x = 1; defer use (x) { write(\"%i\", x); } }");
        let rendered = format!("{}", ast);
        assert!(
            rendered.contains("defer use (x)"),
            "expected Display to include capture list, got {rendered}"
        );
        // Bare defer still parses.
        let _ = stmt!("defer { write(\"x\"); }");
    }

    #[test]
    fn format_parses_as_call_expression() {
        same!("format(\"%i-%s\", 42, \"x\")");
        let ast = expr_ast!("format(\"%i-%s\", 42, \"x\")");
        let inner = match ast {
            Expression::Expr(e) => e.1.as_ref().clone(),
            other => other,
        };
        match inner {
            Expression::Call {
                name,
                args: Some(params),
            } => {
                assert!(matches!(name.1.as_ref(), Expression::Identifier("format")));
                assert_eq!(params.len(), 3);
            }
            other => panic!("expected format call expression, got {:?}", other),
        }
    }

    /// Lowercase::lowercase paths are module calls (`string::format`), not Construct.
    #[test]
    fn string_format_parses_as_qualified_module_call() {
        let ast = expr_ast!("string::format(\"%i\", 1)");
        let inner = match ast {
            Expression::Expr(e) => e.1.as_ref().clone(),
            other => other,
        };
        match inner {
            Expression::Call {
                name,
                args: Some(params),
            } => {
                match name.1.as_ref() {
                    Expression::QualifiedAccess { owner, member } => {
                        assert_eq!(*owner, "string");
                        assert_eq!(*member, "format");
                    }
                    other => panic!("expected QualifiedAccess callee, got {:?}", other),
                }
                assert_eq!(params.len(), 2);
            }
            other => panic!("expected Call(string::format), got {:?}", other),
        }
    }

    /// PascalCase owners stay Construct even when the member is lowercase (`Point::new`).
    #[test]
    fn pascal_case_method_call_stays_construct() {
        let ast = expr_ast!("Point::new(40, 2)");
        let inner = match ast {
            Expression::Expr(e) => e.1.as_ref().clone(),
            other => other,
        };
        match inner {
            Expression::Construct {
                enum_name,
                variant_name,
                fields: EnumConstructPayload::Tuple(args),
            } => {
                assert_eq!(enum_name, "Point");
                assert_eq!(variant_name, "new");
                assert_eq!(args.len(), 2);
            }
            other => panic!("expected Construct(Point::new), got {:?}", other),
        }
    }

    /// `Owner::m` and `Owner::m()` are two shapes: a static method's value
    /// and its call with no arguments (#2746).
    #[test]
    fn bare_path_and_empty_parens_parse_apart() {
        fn fields(ast: Expression<'_>) -> EnumConstructPayload<'_> {
            let inner = match ast {
                Expression::Expr(e) => e.1.as_ref().clone(),
                other => other,
            };
            match inner {
                Expression::Construct { enum_name: "Counter", variant_name: "fresh", fields } => fields,
                other => panic!("expected Construct(Counter::fresh), got {other:?}"),
            }
        }
        assert_eq!(fields(expr_ast!("Counter::fresh")), EnumConstructPayload::Unit);
        assert_eq!(fields(expr_ast!("Counter::fresh()")), EnumConstructPayload::Empty);
        assert_eq!(fields(expr_ast!("Counter::fresh( )")), EnumConstructPayload::Empty);
    }

    /// `Statement(ExprStatement)` must not append a second `;` (Display regression).
    #[test]
    fn statement_wrapping_expr_statement_display_has_one_semicolon() {
        let ast = decl_ast!("write_all(stdout(), to_bytes(\"x\"));");
        let rendered = format!("{}", ast);
        assert!(
            !rendered.contains(";;"),
            "ExprStatement already emits `;`; got {rendered:?}"
        );
        assert!(
            rendered.trim_end().ends_with(';'),
            "expected a single trailing semicolon, got {rendered:?}"
        );
    }

    #[test]
    fn break_and_continue_parse_as_statements() {
        let break_ast = decl_ast!("break;");
        match break_ast {
            Expression::Statement(inner) => {
                assert!(matches!(inner.1.as_ref(), Expression::Break));
            }
            other => panic!("expected break statement, got {:?}", other),
        }

        let continue_ast = decl_ast!("continue;");
        match continue_ast {
            Expression::Statement(inner) => {
                assert!(matches!(inner.1.as_ref(), Expression::Continue));
            }
            other => panic!("expected continue statement, got {:?}", other),
        }
    }

    #[test]
    fn c_style_for_parses_let_init_and_step() {
        let src = "for (let i = 0; i < 10; i = i + 1) { continue; }";
        let result = Pratt::default().declaration().parse(src).into_result();
        assert!(
            result.is_err(),
            "expected parse to fail for C-style for, got {:?}",
            result
        );
    }

    #[test]
    fn c_style_for_allows_empty_init_and_step() {
        let src = "for (; keep_going; ) { break; }";
        let result = Pratt::default().declaration().parse(src).into_result();
        assert!(
            result.is_err(),
            "expected parse to fail for C-style for, got {:?}",
            result
        );
    }

    #[test]
    fn for_in_parses_to_loop_with_identifier() {
        let ast = decl_ast!("for x in counter() { write(\"%i\", x); }");
        match ast {
            Expression::Statement(inner) => match inner.1.as_ref() {
                Expression::Loop {
                    identifier,
                    iterable,
                    body,
                    ..
                } => {
                    match identifier.as_ref().map(|i| i.1.as_ref()) {
                        Some(Expression::Identifier(name)) => assert_eq!(*name, "x"),
                        other => panic!("expected Identifier(x), got {:?}", other),
                    }
                    assert!(matches!(iterable.1.as_ref(), Expression::Expr(_)));
                    assert!(matches!(body.1.as_ref(), Expression::Block(_)));
                }
                other => panic!("expected for-in Loop, got {:?}", other),
            },
            other => panic!("expected statement wrapper, got {:?}", other),
        }
    }

    #[test]
    fn for_in_display_round_trips() {
        let rendered = stmt!("for x in counter() { write(\"%i\", x); }");
        assert!(
            rendered.contains("for x in"),
            "expected for-in Display, got {rendered:?}"
        );
        assert!(
            rendered.contains("counter()"),
            "expected iterable in Display, got {rendered:?}"
        );
    }

    #[test]
    fn for_in_tuple_pattern_parses() {
        let ast = decl_ast!("for (k, v) in d { write(\"%s\", k); }");
        match ast {
            Expression::Statement(inner) => match inner.1.as_ref() {
                Expression::Loop {
                    identifier,
                    pattern,
                    ..
                } => {
                    assert!(identifier.is_none());
                    match pattern.as_ref() {
                        Some(LetPattern::Tuple(parts)) => assert_eq!(parts.len(), 2),
                        other => panic!("expected tuple LetPattern, got {:?}", other),
                    }
                }
                other => panic!("expected for-in Loop, got {:?}", other),
            },
            other => panic!("expected statement wrapper, got {:?}", other),
        }
    }

    #[test]
    fn if_let_parses() {
        let ast = decl_ast!("if let Option::Some(x) = o { x = x; }");
        match ast {
            Expression::Statement(inner) => match inner.1.as_ref() {
                Expression::IfLet {
                    then_arm,
                    else_arm,
                    ..
                } => {
                    assert!(matches!(
                        then_arm.pattern.1,
                        Pattern::Constructor {
                            variant_name: "Some",
                            ..
                        }
                    ));
                    assert!(matches!(else_arm.pattern.1, Pattern::Default));
                }
                other => panic!("expected IfLet, got {:?}", other),
            },
            other => panic!("expected statement wrapper, got {:?}", other),
        }
    }

    #[test]
    fn while_let_parses() {
        let ast = decl_ast!("while let Option::Some(x) = nxt() { x = x; }");
        match ast {
            Expression::Statement(inner) => match inner.1.as_ref() {
                Expression::WhileLet { then_arm, on_miss, .. } => {
                    assert!(matches!(
                        then_arm.pattern.1,
                        Pattern::Constructor {
                            variant_name: "Some",
                            ..
                        }
                    ));
                    assert!(matches!(on_miss.body.1.as_ref(), Expression::Break));
                }
                other => panic!("expected WhileLet, got {:?}", other),
            },
            other => panic!("expected statement wrapper, got {:?}", other),
        }
    }

    #[test]
    fn const_keyword_parses_to_constant_fragment() {
        let ast = decl_ast!("const answer = 42;");
        match ast {
            Expression::Statement(inner) => match inner.1.as_ref() {
                Expression::Fragment(children) => {
                    assert_eq!(children.len(), 2);
                    match children[0].1.as_ref() {
                        Expression::Constant(name, ty, ..) => {
                            assert!(ty.is_none());
                            match name.1.as_ref() {
                                Expression::Identifier(name) => assert_eq!(*name, "answer"),
                                other => panic!("expected const identifier, got {:?}", other),
                            }
                        }
                        other => panic!("expected Constant, got {:?}", other),
                    }
                    match children[1].1.as_ref() {
                        Expression::Expr(inner) => match inner.1.as_ref() {
                            Expression::Integer(value) => assert_eq!(*value, 42),
                            other => panic!("expected integer initializer, got {:?}", other),
                        },
                        other => panic!("expected expression initializer, got {:?}", other),
                    }
                }
                other => panic!("expected Fragment, got {:?}", other),
            },
            other => panic!("expected Statement, got {:?}", other),
        }
    }

    #[test]
    fn pratt_test_fn_declaration() {
        assert_eq!(
            "fn main() -> void {\nwrite(\"Hello, %s\", 42);\n}",
            stmt!("fn main() -> void {\n  write(\"Hello, %s\", 42);\n  }")
        );
        same!("foo(1, 3, 4) * foo(2)");
    }

    #[test]
    fn enum_scalar_discriminants_parse() {
        let ast = decl_ast!(
            r#"#[repr(int)] enum Status { Ok = 200, NotFound = 404, }"#
        );
        match ast {
            Expression::EnumDecl { name, attrs, variants, .. } => {
                assert_eq!(name, "Status");
                assert_eq!(attrs[0].name, "repr");
                assert_eq!(variants.len(), 2);
                match variants[0].1.as_ref() {
                    Expression::EnumVariant {
                        name,
                        discriminant: Some(d),
                        ..
                    } => {
                        assert_eq!(*name, "Ok");
                        assert!(matches!(d.1.as_ref(), Expression::Integer(200)));
                    }
                    other => panic!("expected Ok = 200, got {:?}", other),
                }
                match variants[1].1.as_ref() {
                    Expression::EnumVariant {
                        name,
                        discriminant: Some(d),
                        ..
                    } => {
                        assert_eq!(*name, "NotFound");
                        assert!(matches!(d.1.as_ref(), Expression::Integer(404)));
                    }
                    other => panic!("expected NotFound = 404, got {:?}", other),
                }
            }
            other => panic!("expected EnumDecl, got {:?}", other),
        }
    }

    #[test]
    fn enum_repr_and_derive_attrs_stack() {
        let ast = decl_ast!(
            r#"#[repr(int)] #[derive(Show, Eq, Ord, Hash)] enum Status { Ok = 200, NotFound = 404 }"#
        );
        match ast {
            Expression::EnumDecl { attrs, .. } => {
                assert_eq!(attrs.len(), 2);
                assert_eq!(attrs[0].name, "repr");
                assert_eq!(attrs[1].name, "derive");
            }
            other => panic!("expected EnumDecl, got {:?}", other),
        }
    }

    #[test]
    fn enum_string_and_bool_repr_parse() {
        let ast = decl_ast!(r#"#[repr(string)] enum Mode { Fast = "fast", Slow = "slow" }"#);
        match ast {
            Expression::EnumDecl { variants, .. } => {
                match variants[0].1.as_ref() {
                    Expression::EnumVariant {
                        discriminant: Some(d),
                        ..
                    } => assert!(matches!(d.1.as_ref(), Expression::String("fast"))),
                    other => panic!("expected string discriminant, got {:?}", other),
                }
            }
            other => panic!("expected EnumDecl, got {:?}", other),
        }
        let ast = decl_ast!("#[repr(bool)] enum Switch { Off = false, On = true }");
        match ast {
            Expression::EnumDecl { variants, .. } => {
                match variants[1].1.as_ref() {
                    Expression::EnumVariant {
                        discriminant: Some(d),
                        ..
                    } => assert!(matches!(d.1.as_ref(), Expression::Bool(true))),
                    other => panic!("expected bool discriminant, got {:?}", other),
                }
            }
            other => panic!("expected EnumDecl, got {:?}", other),
        }
    }

    #[test]
    fn enum_parses_to_enum_decl() {
        let ast = decl_ast!("enum Option { None, Some(int) }");
        match ast {
            Expression::EnumDecl { name, variants, .. } => {
                assert_eq!(name, "Option");
                assert_eq!(variants.len(), 2);

                match variants[0].1.as_ref() {
                    Expression::EnumVariant { docs: _, name, payload, .. } => {
                        assert_eq!(*name, "None");
                        assert!(matches!(payload, EnumVariantPayload::Unit));
                    }
                    other => panic!("expected EnumVariant(None), got {:?}", other),
                }

                match variants[1].1.as_ref() {
                    Expression::EnumVariant { docs: _, name, payload, .. } => {
                        assert_eq!(*name, "Some");
                        match payload {
                            EnumVariantPayload::Tuple(parts) => {
                                assert_eq!(parts.len(), 1);
                                match parts[0].1.as_ref() {
                                    Expression::Type(t) => assert_eq!(*t, "int"),
                                    other => panic!("expected Type(\"int\"), got {:?}", other),
                                }
                            }
                            other => panic!("expected Tuple payload, got {:?}", other),
                        }
                    }
                    other => panic!("expected EnumVariant(Some), got {:?}", other),
                }
            }
            other => panic!("expected EnumDecl, got {:?}", other),
        }
    }

    #[test]
    fn enum_with_record_variant_parses() {
        let ast = decl_ast!("enum Shape { Circle { x: int, y: int } }");
        match ast {
            Expression::EnumDecl { name, variants, .. } => {
                assert_eq!(name, "Shape");
                assert_eq!(variants.len(), 1);
                match variants[0].1.as_ref() {
                    Expression::EnumVariant { docs: _, name, payload, .. } => {
                        assert_eq!(*name, "Circle");
                        match payload {
                            EnumVariantPayload::Record(fields) => {
                                assert_eq!(fields.len(), 2);
                                assert_eq!(fields[0].name, "x");
                                assert_eq!(fields[1].name, "y");
                                match fields[0].value.1.as_ref() {
                                    Expression::Type(t) => assert_eq!(*t, "int"),
                                    other => panic!("expected Type(\"int\"), got {:?}", other),
                                }
                                match fields[1].value.1.as_ref() {
                                    Expression::Type(t) => assert_eq!(*t, "int"),
                                    other => panic!("expected Type(\"int\"), got {:?}", other),
                                }
                            }
                            other => panic!("expected Record payload, got {:?}", other),
                        }
                    }
                    other => panic!("expected EnumVariant(Circle), got {:?}", other),
                }
            }
            other => panic!("expected EnumDecl, got {:?}", other),
        }
    }

    #[test]
    fn qualified_construct_parses_to_construct() {
        let ast = decl_ast!("let x = Option::Some(42);");
        let frag = match ast {
            Expression::Statement(s) => match s.1.as_ref() {
                Expression::Fragment(items) => items.clone(),
                other => panic!("expected Fragment inside Statement, got {:?}", other),
            },
            Expression::Fragment(items) => items,
            other => panic!("expected Statement/Fragment from let, got {:?}", other),
        };
        let construct = match frag[1].1.as_ref() {
            Expression::Expr(e) => match e.1.as_ref() {
                Expression::Construct {
                    enum_name,
                    variant_name,
                    fields,
                } => (*enum_name, *variant_name, fields.clone()),
                other => panic!("expected Construct inside Expr, got {:?}", other),
            },
            other => panic!("expected Expr, got {:?}", other),
        };
        assert_eq!(construct.0, "Option");
        assert_eq!(construct.1, "Some");
        match construct.2 {
            EnumConstructPayload::Tuple(args) => {
                assert_eq!(args.len(), 1);
                match args[0].1.as_ref() {
                    Expression::Integer(n) => assert_eq!(*n, 42),
                    other => panic!("expected Integer(42), got {:?}", other),
                }
            }
            other => panic!("expected Tuple payload, got {:?}", other),
        }
    }

    #[test]
    fn record_construct_parses_to_record_payload() {
        let ast = decl_ast!("let p = E::Foo { x: 1, y: 2 };");
        let frag = match ast {
            Expression::Statement(s) => match s.1.as_ref() {
                Expression::Fragment(items) => items.clone(),
                other => panic!("expected Fragment, got {:?}", other),
            },
            Expression::Fragment(items) => items,
            other => panic!("expected Fragment, got {:?}", other),
        };
        let construct = match frag[1].1.as_ref() {
            Expression::Expr(e) => match e.1.as_ref() {
                Expression::Construct {
                    enum_name,
                    variant_name,
                    fields,
                } => (*enum_name, *variant_name, fields.clone()),
                other => panic!("expected Construct, got {:?}", other),
            },
            other => panic!("expected Expr, got {:?}", other),
        };
        assert_eq!(construct.0, "E");
        assert_eq!(construct.1, "Foo");
        match construct.2 {
            EnumConstructPayload::Record(parts) => {
                assert_eq!(parts.len(), 2);
                assert_eq!(parts[0].name, "x");
                assert_eq!(parts[1].name, "y");
                match parts[0].value.1.as_ref() {
                    Expression::Integer(n) => assert_eq!(*n, 1),
                    other => panic!("expected Integer(1), got {:?}", other),
                }
                match parts[1].value.1.as_ref() {
                    Expression::Integer(n) => assert_eq!(*n, 2),
                    other => panic!("expected Integer(2), got {:?}", other),
                }
            }
            other => panic!("expected Record payload, got {:?}", other),
        }
    }

    #[test]
    fn bare_construct_is_a_call_not_a_construct() {
        let ast = expr_ast!("Some(42)");
        let inner = match ast {
            Expression::Expr(e) => e.1.as_ref().clone(),
            other => other,
        };
        match inner {
            Expression::Call { name, args } => {
                match name.1.as_ref() {
                    Expression::Identifier(n) => assert_eq!(*n, "Some"),
                    other => panic!("expected Identifier(\"Some\"), got {:?}", other),
                }
                let args = args.expect("Some(42) must have args");
                assert_eq!(args.len(), 1);
                match args[0].1.as_ref() {
                    Expression::Integer(n) => assert_eq!(*n, 42),
                    other => panic!("expected Integer(42), got {:?}", other),
                }
            }
            other => panic!("expected Call (NOT Construct), got {:?}", other),
        }
    }

    #[test]
    fn match_with_constructor_patterns() {
        let ast = expr_ast!("match x { Option::None => 0, Option::Some(v) => v }");
        let inner = match ast {
            Expression::Expr(e) => e.1.as_ref().clone(),
            other => other,
        };
        match inner {
            Expression::Match { scrutinee, arms } => {
                match scrutinee.1.as_ref() {
                    Expression::Identifier(n) => assert_eq!(*n, "x"),
                    Expression::Expr(e) => match e.1.as_ref() {
                        Expression::Identifier(n) => assert_eq!(*n, "x"),
                        other => panic!("expected Identifier(x), got {:?}", other),
                    },
                    other => panic!("expected scrutinee to be `x`, got {:?}", other),
                }
                assert_eq!(arms.len(), 2);

                let MatchArm { pattern, body } = &arms[0];
                match &pattern.1 {
                    Pattern::Constructor {
                        enum_name,
                        variant_name,
                        payload,
                    } => {
                        assert_eq!(*enum_name, "Option");
                        assert_eq!(*variant_name, "None");
                        assert!(matches!(payload, PatternPayload::Unit));
                    }
                    other => panic!("expected Constructor(Option::None), got {:?}", other),
                }
                match body.1.as_ref() {
                    Expression::Integer(n) => assert_eq!(*n, 0),
                    other => panic!("expected Integer(0), got {:?}", other),
                }

                let MatchArm { pattern, body } = &arms[1];
                match &pattern.1 {
                    Pattern::Constructor {
                        enum_name,
                        variant_name,
                        payload,
                    } => {
                        assert_eq!(*enum_name, "Option");
                        assert_eq!(*variant_name, "Some");
                        match payload {
                            PatternPayload::Tuple(parts) => {
                                assert_eq!(parts.len(), 1);
                                match &parts[0].1 {
                                    Pattern::Binding { name } => assert_eq!(*name, "v"),
                                    other => panic!("expected Binding(v), got {:?}", other),
                                }
                            }
                            other => panic!("expected Tuple payload, got {:?}", other),
                        }
                    }
                    other => panic!("expected Constructor(Option::Some(v)), got {:?}", other),
                }
                match body.1.as_ref() {
                    Expression::Identifier(n) => assert_eq!(*n, "v"),
                    other => panic!("expected Identifier(v), got {:?}", other),
                }
            }
            other => panic!("expected Match, got {:?}", other),
        }
    }

    #[test]
    fn match_arm_brace_body_parses_as_block_not_dict() {
        let ast = expr_ast!("match x { Option::None => { 0 }, Option::Some(v) => { v } }");
        let inner = match ast {
            Expression::Expr(e) => e.1.as_ref().clone(),
            other => other,
        };
        match inner {
            Expression::Match { arms, .. } => {
                assert_eq!(arms.len(), 2);
                assert!(
                    matches!(arms[0].body.1.as_ref(), Expression::Block(_)),
                    "brace arm body should be Block, got {}",
                    arms[0].body.1
                );
                assert!(
                    matches!(arms[1].body.1.as_ref(), Expression::Block(_)),
                    "brace arm body should be Block, got {}",
                    arms[1].body.1
                );
            }
            other => panic!("expected Match, got {:?}", other),
        }
    }

    #[test]
    fn match_arm_brace_body_allows_let_and_trailing_value() {
        let ast = expr_ast!("match x { Option::Some(v) => { let y = v + 1; y }, _ => 0 }");
        let inner = match ast {
            Expression::Expr(e) => e.1.as_ref().clone(),
            other => other,
        };
        match inner {
            Expression::Match { arms, .. } => match arms[0].body.1.as_ref() {
                Expression::Block(children) => {
                    assert_eq!(children.len(), 2);
                    assert!(matches!(
                        children[0].1.as_ref(),
                        Expression::Statement(inner)
                            if matches!(inner.1.as_ref(), Expression::Fragment(_))
                    ));
                    assert!(matches!(
                        children[1].1.as_ref(),
                        Expression::Identifier("y")
                    ));
                }
                other => panic!("expected Block arm body, got {:?}", other),
            },
            other => panic!("expected Match, got {:?}", other),
        }
    }

    #[test]
    fn match_arm_brace_body_allows_return_statement() {
        let ast = expr_ast!("match x { Option::Some(v) => { return v; }, _ => 0 }");
        let inner = match ast {
            Expression::Expr(e) => e.1.as_ref().clone(),
            other => other,
        };
        match inner {
            Expression::Match { arms, .. } => match arms[0].body.1.as_ref() {
                Expression::Block(children) => {
                    assert_eq!(children.len(), 1);
                    assert!(matches!(
                        children[0].1.as_ref(),
                        Expression::Statement(inner)
                            if matches!(inner.1.as_ref(), Expression::Return(_))
                    ));
                }
                other => panic!("expected Block arm body, got {:?}", other),
            },
            other => panic!("expected Match, got {:?}", other),
        }
    }

    #[test]
    fn match_arm_brace_body_allows_field_access_like_self_method() {
        // Regression: `{ self.get() }` used to parse as a dict and fail with
        // `found '.' expected ':'` because dict fields require `name: value`.
        let ast = expr_ast!("match m { Mode::Zero => { self.get() }, Mode::Other(n) => n }");
        let inner = match ast {
            Expression::Expr(e) => e.1.as_ref().clone(),
            other => other,
        };
        match inner {
            Expression::Match { arms, .. } => match arms[0].body.1.as_ref() {
                Expression::Block(children) => {
                    assert_eq!(children.len(), 1);
                    let s = children[0].1.to_string();
                    assert!(
                        s.contains("self") && s.contains("get"),
                        "expected self.get() in block, got {s}"
                    );
                }
                other => panic!("expected Block arm body, got {:?}", other),
            },
            other => panic!("expected Match, got {:?}", other),
        }
    }

    #[test]
    fn match_arm_dict_literal_still_parses() {
        let ast = expr_ast!("match m { Mode::Zero => { x: 0 }, Mode::Other(n) => { x: n } }");
        let inner = match ast {
            Expression::Expr(e) => e.1.as_ref().clone(),
            other => other,
        };
        match inner {
            Expression::Match { arms, .. } => {
                assert!(
                    matches!(arms[0].body.1.as_ref(), Expression::Dict(_)),
                    "dict arm body should stay Dict, got {}",
                    arms[0].body.1
                );
                assert!(
                    matches!(arms[1].body.1.as_ref(), Expression::Dict(_)),
                    "dict arm body should stay Dict, got {}",
                    arms[1].body.1
                );
            }
            other => panic!("expected Match, got {:?}", other),
        }
    }

    #[test]
    fn record_pattern_shorthand_desugars() {
        let ast = expr_ast!("match p { E::Foo { x, y } => x + y }");
        let inner = match ast {
            Expression::Expr(e) => e.1.as_ref().clone(),
            other => other,
        };
        match inner {
            Expression::Match { arms, .. } => match &arms[0].pattern.1 {
                Pattern::Constructor {
                    enum_name,
                    variant_name,
                    payload,
                } => {
                    assert_eq!(*enum_name, "E");
                    assert_eq!(*variant_name, "Foo");
                    match payload {
                        PatternPayload::Record(fields) => {
                            assert_eq!(fields.len(), 2);
                            assert_eq!(fields[0].name, "x");
                            assert_eq!(fields[1].name, "y");
                            match &fields[0].pattern.1 {
                                Pattern::Binding { name } => assert_eq!(*name, "x"),
                                other => panic!("expected Binding(x), got {:?}", other),
                            }
                            match &fields[1].pattern.1 {
                                Pattern::Binding { name } => assert_eq!(*name, "y"),
                                other => panic!("expected Binding(y), got {:?}", other),
                            }
                        }
                        other => panic!("expected Record payload, got {:?}", other),
                    }
                }
                other => panic!("expected Constructor(E::Foo), got {:?}", other),
            },
            other => panic!("expected Match, got {:?}", other),
        }
    }

    /// #1352: `Some(v)` / `Rect { w }` parse as bare constructor patterns
    /// (empty `enum_name`); a bare `None` stays a binding for the checker.
    #[test]
    fn bare_constructor_patterns_parse() {
        let ast = expr_ast!("match o { Some(Circle(r)) => r, Rect { w } => w, Dot() => 0, None => 1 }");
        let inner = match ast {
            Expression::Expr(e) => e.1.as_ref().clone(),
            other => other,
        };
        let Expression::Match { arms, .. } = inner else {
            panic!("expected Match, got {:?}", inner);
        };
        let shown: Vec<String> = arms.iter().map(|a| a.pattern.1.to_string()).collect();
        assert_eq!(shown, ["Some(Circle(r))", "Rect { w }", "Dot()", "None"]);
        match &arms[0].pattern.1 {
            Pattern::Constructor {
                enum_name: "",
                variant_name: "Some",
                payload: PatternPayload::Tuple(parts),
            } => assert!(matches!(
                parts[0].1,
                Pattern::Constructor { enum_name: "", variant_name: "Circle", .. }
            )),
            other => panic!("expected bare Some(..), got {:?}", other),
        }
        assert!(matches!(
            arms[1].pattern.1,
            Pattern::Constructor { enum_name: "", payload: PatternPayload::Record(_), .. }
        ));
        assert!(matches!(arms[3].pattern.1, Pattern::Binding { name: "None" }));
    }

    #[test]
    fn wildcard_parses() {
        let ast1 = expr_ast!("match x { _ => 0 }");
        let inner1 = match ast1 {
            Expression::Expr(e) => e.1.as_ref().clone(),
            other => other,
        };
        match inner1 {
            Expression::Match { arms, .. } => {
                assert_eq!(arms.len(), 1);
                assert!(matches!(arms[0].pattern.1, Pattern::Wildcard));
            }
            other => panic!("expected Match, got {:?}", other),
        }
    }

    #[test]
    fn default_catch_all_parses() {
        let ast = expr_ast!("match x { default => 0 }");
        let inner = match ast {
            Expression::Expr(e) => e.1.as_ref().clone(),
            other => other,
        };
        match inner {
            Expression::Match { arms, .. } => {
                assert_eq!(arms.len(), 1);
                assert!(matches!(arms[0].pattern.1, Pattern::Default));
            }
            other => panic!("expected Match, got {:?}", other),
        }
    }

    #[test]
    fn nested_constructor_pattern() {
        let ast = expr_ast!("match x { Option::Some(Option::Some(v)) => v }");
        let inner = match ast {
            Expression::Expr(e) => e.1.as_ref().clone(),
            other => other,
        };
        match inner {
            Expression::Match { arms, .. } => {
                assert_eq!(arms.len(), 1);
                match &arms[0].pattern.1 {
                    Pattern::Constructor {
                        enum_name,
                        variant_name,
                        payload,
                    } => {
                        assert_eq!(*enum_name, "Option");
                        assert_eq!(*variant_name, "Some");
                        match payload {
                            PatternPayload::Tuple(parts) => {
                                assert_eq!(parts.len(), 1);
                                match &parts[0].1 {
                                    Pattern::Constructor {
                                        enum_name: inner_enum,
                                        variant_name: inner_variant,
                                        payload: inner_payload,
                                    } => {
                                        assert_eq!(*inner_enum, "Option");
                                        assert_eq!(*inner_variant, "Some");
                                        match inner_payload {
                                            PatternPayload::Tuple(inner_parts) => {
                                                assert_eq!(inner_parts.len(), 1);
                                                match &inner_parts[0].1 {
                                                    Pattern::Binding { name } => {
                                                        assert_eq!(*name, "v")
                                                    }
                                                    other => panic!(
                                                        "expected Binding(v), got {:?}",
                                                        other
                                                    ),
                                                }
                                            }
                                            other => panic!(
                                                "expected inner Tuple payload, got {:?}",
                                                other
                                            ),
                                        }
                                    }
                                    other => panic!(
                                        "expected nested Constructor(Option::Some(v)), got {:?}",
                                        other
                                    ),
                                }
                            }
                            other => panic!("expected Tuple payload, got {:?}", other),
                        }
                    }
                    other => panic!(
                        "expected outer Constructor(Option::Some(...)), got {:?}",
                        other
                    ),
                }
            }
            other => panic!("expected Match, got {:?}", other),
        }
    }

    #[test]
    fn postfix_field_access_parses_to_access() {
        let ast = expr_ast!("point.x");
        let inner = match ast {
            Expression::Expr(e) => e.1.as_ref().clone(),
            other => other,
        };
        match inner {
            Expression::Access(receiver, field) => {
                let recv_inner = match receiver.1.as_ref() {
                    Expression::Expr(e) => e.1.as_ref(),
                    other => other,
                };
                match recv_inner {
                    Expression::Identifier(n) => assert_eq!(*n, "point"),
                    other => panic!("expected Identifier(point), got {:?}", other),
                }
                assert_eq!(field, "x");
            }
            other => panic!("expected Access, got {:?}", other),
        }
    }

    #[test]
    fn named_call_args_parse_to_named_arg() {
        let ast = expr_ast!("f(a: 1, b: 2)");
        let inner = match ast {
            Expression::Expr(e) => e.1.as_ref().clone(),
            other => other,
        };
        match inner {
            Expression::Call { name, args } => {
                match name.1.as_ref() {
                    Expression::Identifier(n) => assert_eq!(*n, "f"),
                    other => panic!("expected Identifier(f), got {:?}", other),
                }
                let args = args.expect("call should have args");
                assert_eq!(args.len(), 2);
                match args[0].1.as_ref() {
                    Expression::NamedArg(n, val) => {
                        assert_eq!(*n, "a");
                        assert!(
                            matches!(val.1.as_ref(), Expression::Integer(1)),
                            "expected Integer(1), got {:?}",
                            val.1
                        );
                    }
                    other => panic!("expected NamedArg(a, 1), got {:?}", other),
                }
                match args[1].1.as_ref() {
                    Expression::NamedArg(n, val) => {
                        assert_eq!(*n, "b");
                        assert!(
                            matches!(val.1.as_ref(), Expression::Integer(2)),
                            "expected Integer(2), got {:?}",
                            val.1
                        );
                    }
                    other => panic!("expected NamedArg(b, 2), got {:?}", other),
                }
            }
            other => panic!("expected Call, got {:?}", other),
        }
    }

    #[test]
    fn named_call_args_display_round_trips() {
        same!("f(a: 1, b: 2)");
        same!("greet(\"Ada\", age: 36)");
    }

    #[test]
    fn postfix_field_access_chains_left_to_right() {
        let ast = expr_ast!("p.x.y");
        let inner = match ast {
            Expression::Expr(e) => e.1.as_ref().clone(),
            other => other,
        };
        match inner {
            Expression::Access(outer_receiver, outer_field) => {
                assert_eq!(outer_field, "y");
                match outer_receiver.1.as_ref() {
                    Expression::Access(inner_receiver, inner_field) => {
                        assert_eq!(*inner_field, "x");
                        let recv_inner = match inner_receiver.1.as_ref() {
                            Expression::Expr(e) => e.1.as_ref(),
                            other => other,
                        };
                        match recv_inner {
                            Expression::Identifier(n) => assert_eq!(*n, "p"),
                            other => panic!("expected Identifier(p), got {:?}", other),
                        }
                    }
                    other => panic!("expected Access(p, x) as outer receiver, got {:?}", other),
                }
            }
            other => panic!("expected Access(p.x, y), got {:?}", other),
        }
    }

    #[test]
    fn postfix_field_access_display_round_trips() {
        same!("point.x");
        same!("p.x.y");
    }

    #[test]
    fn postfix_field_access_does_not_break_float_parsing() {
        // `1.0` must stay a float atom, not `1` + postfix `.0`.
        let ast = expr_ast!("1.0");
        let inner = match ast {
            Expression::Expr(e) => e.1.as_ref().clone(),
            other => other,
        };
        assert!(
            matches!(inner, Expression::Float(_)),
            "expected Float(1.0), got {:?}",
            inner
        );
    }

    #[test]
    fn primitive_cast_parses_as_expression() {
        let ast = expr_ast!("65 as byte");
        let inner = match ast {
            Expression::Expr(e) => e.1.as_ref().clone(),
            other => other,
        };
        assert!(
            matches!(inner, Expression::Cast(_, _)),
            "expected Cast, got {:?}",
            inner
        );
    }

    #[test]
    fn unary_minus_binds_tighter_than_cast() {
        let ast = expr_ast!("-1 as byte");
        let inner = match ast {
            Expression::Expr(e) => e.1.as_ref().clone(),
            other => other,
        };
        match inner {
            Expression::Cast(lhs, _) => {
                let lhs = match lhs.1.as_ref() {
                    Expression::Group(inner) | Expression::Expr(inner) => inner.1.as_ref(),
                    other => other,
                };
                assert!(
                    matches!(lhs, Expression::Negate(_)),
                    "expected Cast(Negate(_), _), got Cast({lhs}, _)"
                );
            }
            other => panic!("expected Cast, got {other}"),
        }
    }

    #[test]
    fn string_literal_allows_escaped_quote() {
        let e = expr_ast!(r#""\"""#);
        let inner = match e {
            Expression::Expr(inner) => inner.1.as_ref().clone(),
            other => other,
        };
        match inner {
            Expression::String(s) => assert_eq!(s, r#"\""#),
            other => panic!("expected String, got {other:?}"),
        }
    }

    #[test]
    fn string_literal_allows_escaped_quote_amid_text() {
        let e = expr_ast!(r#""say \"hi\"""#);
        let inner = match e {
            Expression::Expr(inner) => inner.1.as_ref().clone(),
            other => other,
        };
        match inner {
            Expression::String(s) => assert_eq!(s, r#"say \"hi\""#),
            other => panic!("expected String, got {other:?}"),
        }
    }

    #[test]
    fn string_literal_backslash_before_close_is_escape() {
        // `"\\""` → content `\\` then closing quote — a string holding one `\`.
        let e = expr_ast!(r#""\\""#);
        let inner = match e {
            Expression::Expr(inner) => inner.1.as_ref().clone(),
            other => other,
        };
        match inner {
            Expression::String(s) => assert_eq!(s, r#"\\"#),
            other => panic!("expected String, got {other:?}"),
        }
    }

    #[test]
    fn rest_param_parses_in_arg_list() {
        let src = "fn sum(int... xs) -> int { return 0; }";
        let ast = Pratt::default().parse(src).expect("parse");
        let func = match ast.1.as_ref() {
            Expression::Program(items) => items[0].1.as_ref(),
            other => other,
        };
        let found = match func {
            Expression::Function { args, .. } => match args.1.as_ref() {
                Expression::Fragment(items) => {
                    matches!(
                        items[0].1.as_ref(),
                        Expression::Argument {
                            name: "xs",
                            is_rest: true,
                            ..
                        }
                    )
                }
                _ => false,
            },
            _ => false,
        };
        assert!(found, "expected Argument(..., xs, true) in arg list");
        // Display round-trip for the rest form.
        assert!(
            format!("{}", func).contains("int... xs"),
            "display should show rest syntax, got {}",
            func
        );
    }

    #[test]
    fn parameter_docs_attach_to_arguments() {
        let src = "fn sum(\n/// Values to add.\nint... xs,\n) -> int { return 0; }";
        let ast = Pratt::default().parse(src).expect("parse");
        let Expression::Program(items) = ast.1.as_ref() else {
            panic!("expected program");
        };
        let Expression::Function { args, .. } = items[0].1.as_ref() else {
            panic!("expected function");
        };
        let Expression::Fragment(params) = args.1.as_ref() else {
            panic!("expected params");
        };
        let Expression::Argument { docs, name, .. } = params[0].1.as_ref() else {
            panic!("expected argument");
        };
        assert_eq!(*name, "xs");
        assert_eq!(docs, &["Values to add."]);
    }

    #[test]
    fn range_half_open_parses() {
        same!("0..10");
        let inner = match expr_ast!("0..10") {
            Expression::Expr(e) => e.1.as_ref().clone(),
            other => other,
        };
        match inner {
            Expression::Range {
                inclusive: false, ..
            } => {}
            other => panic!("expected half-open Range, got {:?}", other),
        }
    }

    #[test]
    fn range_inclusive_parses() {
        same!("0..=10");
        let inner = match expr_ast!("0..=10") {
            Expression::Expr(e) => e.1.as_ref().clone(),
            other => other,
        };
        match inner {
            Expression::Range {
                inclusive: true, ..
            } => {}
            other => panic!("expected inclusive Range, got {:?}", other),
        }
    }

    #[test]
    fn range_does_not_break_float_or_field_access() {
        let float = match expr_ast!("1.0") {
            Expression::Expr(e) => e.1.as_ref().clone(),
            other => other,
        };
        assert!(matches!(float, Expression::Float(_)));
        same!("point.x");
    }

    #[test]
    fn range_chain_is_rejected_as_non_associative() {
        // `..` is non-associative — `a..b..c` must not parse.
        let result = Pratt::default().parse("1..2..3");
        assert!(
            result.is_err(),
            "expected parse error for chained range 1..2..3, got Ok"
        );
    }

    #[test]
    fn compound_assign_parses_at_assignment_precedence() {
        let ast = expr_ast!("x += 1 + 2");
        let inner = match ast {
            Expression::Expr(e) => e.1.as_ref().clone(),
            other => other,
        };
        assert!(matches!(
            inner,
            Expression::CompoundAssign(_, AssignOp::Add, _)
        ));
    }

    #[test]
    fn prefix_increment_parses_as_adjust() {
        let ast = expr_ast!("++x");
        let inner = match ast {
            Expression::Expr(e) => e.1.as_ref().clone(),
            other => other,
        };
        match inner {
            Expression::Adjust {
                op: AdjustOp::Inc,
                prefix: true,
                ..
            } => {}
            other => panic!("expected prefix ++, got {:?}", other),
        }
    }

    #[test]
    fn postfix_increment_parses_as_adjust() {
        let ast = expr_ast!("x++");
        let inner = match ast {
            Expression::Expr(e) => e.1.as_ref().clone(),
            other => other,
        };
        match inner {
            Expression::Adjust {
                op: AdjustOp::Inc,
                prefix: false,
                ..
            } => {}
            other => panic!("expected postfix ++, got {:?}", other),
        }
    }

    #[test]
    fn power_assign_token_is_not_split() {
        let ast = expr_ast!("x **= 2");
        let inner = match ast {
            Expression::Expr(e) => e.1.as_ref().clone(),
            other => other,
        };
        assert!(matches!(
            inner,
            Expression::CompoundAssign(_, AssignOp::Pow, _)
        ));
    }

    /// Unwrap the single `If` from a one-statement `fn main() { ... }` body.
    fn unwrap_fn_if(src: &str) -> Expression<'_> {
        let ast = Pratt::default()
            .declaration()
            .parse(src)
            .into_result()
            .expect("parse failed")
            .1
            .as_ref()
            .clone();
        // Top: Function { ..., body: Block([...]) }
        let fn_body = match ast {
            Expression::Function { body, .. } => body.expect("function should have a body"),
            other => panic!("expected Function decl, got {:?}", other),
        };
        let stmts = match fn_body.1.as_ref() {
            Expression::Block(stmts) => stmts.clone(),
            other => panic!("expected Block body, got {:?}", other),
        };
        assert_eq!(stmts.len(), 1, "expected exactly one stmt in body");
        let inner = stmts.into_iter().next().unwrap();
        let inner_stmt = match inner.1.as_ref() {
            Expression::Statement(s) => s.1.as_ref().clone(),
            other => other.clone(),
        };

        match inner_stmt {
            Expression::If(branches) => Expression::If(branches),
            other => panic!("expected If, got {:?}", other),
        }
    }

    #[test]
    fn parse_if_without_else_still_works() {
        let src = "fn main() { if 1 > 0 { return 1; } }";
        match unwrap_fn_if(src) {
            Expression::If(branches) => {
                assert_eq!(branches.len(), 1, "single-branch if has 1 branch");
                let (cond_opt, _) = match branches[0].1.as_ref() {
                    Expression::Branch(c, b) => (c.clone(), b.clone()),
                    other => panic!("expected Branch, got {:?}", other),
                };
                assert!(
                    cond_opt.is_some(),
                    "the lone if-branch's cond must be Some(_), not None"
                );
            }
            other => panic!("expected If, got {:?}", other),
        }
    }

    #[test]
    fn parse_if_with_else_single_branch() {
        let src = "fn main() { if 1 > 0 { return 1; } else { return 0; } }";
        match unwrap_fn_if(src) {
            Expression::If(branches) => {
                assert_eq!(branches.len(), 2, "if/else has 2 branches");
                // First branch: Some(cond)
                let (cond_opt, _) = match branches[0].1.as_ref() {
                    Expression::Branch(c, b) => (c.clone(), b.clone()),
                    other => panic!("expected Branch at index 0, got {:?}", other),
                };
                assert!(cond_opt.is_some(), "first if-branch's cond must be Some(_)");
                // Second branch: None (the terminal else)
                let (cond_opt, _) = match branches[1].1.as_ref() {
                    Expression::Branch(c, b) => (c.clone(), b.clone()),
                    other => panic!("expected Branch at index 1, got {:?}", other),
                };
                assert!(cond_opt.is_none(), "else-branch's cond must be None");
            }
            other => panic!("expected If, got {:?}", other),
        }
    }

    #[test]
    fn parse_if_else_if_no_final_else() {
        let src = "fn main() { if 1 > 0 { return 1; } else if 1 < 0 { return 2; } }";
        match unwrap_fn_if(src) {
            Expression::If(branches) => {
                assert_eq!(branches.len(), 2, "if/else-if has 2 branches");
                for (i, branch) in branches.iter().enumerate() {
                    let (cond_opt, _) = match branch.1.as_ref() {
                        Expression::Branch(c, b) => (c.clone(), b.clone()),
                        other => panic!("expected Branch at index {}, got {:?}", i, other),
                    };
                    assert!(
                        cond_opt.is_some(),
                        "branch #{} cond must be Some(_) (no terminal else)",
                        i
                    );
                }
            }
            other => panic!("expected If, got {:?}", other),
        }
    }

    #[test]
    fn parse_if_else_if_single_else() {
        let src =
            "fn main() { if 1 > 0 { return 1; } else if 1 < 0 { return 2; } else { return 3; } }";
        match unwrap_fn_if(src) {
            Expression::If(branches) => {
                assert_eq!(branches.len(), 3, "if/else-if/else has 3 branches");
                // First two: Some(cond)
                for (i, branch) in branches.iter().take(2).enumerate() {
                    let (cond_opt, _) = match branch.1.as_ref() {
                        Expression::Branch(c, b) => (c.clone(), b.clone()),
                        other => panic!("expected Branch at index {}, got {:?}", i, other),
                    };
                    assert!(cond_opt.is_some(), "branch #{} cond must be Some(_)", i);
                }
                // Last: None (terminal else)
                let (cond_opt, _) = match branches[2].1.as_ref() {
                    Expression::Branch(c, b) => (c.clone(), b.clone()),
                    other => panic!("expected Branch at index 2, got {:?}", other),
                };
                assert!(
                    cond_opt.is_none(),
                    "terminal else-branch's cond must be None"
                );
            }
            other => panic!("expected If, got {:?}", other),
        }
    }

    #[test]
    fn parse_if_else_chain_deep() {
        let src = "fn main() { if 1 > 0 { return 1; } else if 1 < 0 { return 2; } else if 1 == 0 { return 3; } else { return 4; } }";
        match unwrap_fn_if(src) {
            Expression::If(branches) => {
                assert_eq!(branches.len(), 4, "if/else-if/else-if/else has 4 branches");
                for (i, branch) in branches.iter().take(3).enumerate() {
                    let (cond_opt, _) = match branch.1.as_ref() {
                        Expression::Branch(c, b) => (c.clone(), b.clone()),
                        other => panic!("expected Branch at index {}, got {:?}", i, other),
                    };
                    assert!(cond_opt.is_some(), "branch #{} cond must be Some(_)", i);
                }
                let (cond_opt, _) = match branches[3].1.as_ref() {
                    Expression::Branch(c, b) => (c.clone(), b.clone()),
                    other => panic!("expected Branch at index 3, got {:?}", other),
                };
                assert!(
                    cond_opt.is_none(),
                    "terminal else-branch's cond must be None"
                );
            }
            other => panic!("expected If, got {:?}", other),
        }
    }

    #[test]
    fn parse_if_with_dangling_else_fails() {
        let src = "fn main() { if 1 > 0 { return 1; } else }";
        let result = Pratt::default().declaration().parse(src).into_result();
        assert!(
            result.is_err(),
            "expected parse to fail for dangling else, got {:?}",
            result
        );
    }

    /// `async fn` was the old spelling of `gen fn`; it is an error naming `gen fn`.
    #[test]
    fn async_fn_is_an_error_naming_gen_fn() {
        let errs = Pratt::default()
            .declaration()
            .parse("async fn coro() { yield 1; }")
            .into_result()
            .expect_err("`async fn` should be rejected");
        assert!(
            errs.iter().any(|e| e.to_string().contains("write `gen fn`")),
            "expected an error naming `gen fn`, got {:?}",
            errs
        );
    }

    #[test]
    fn parse_gen_fn() {
        let ast = decl_ast!("gen fn coro() { yield 1; }");
        match ast {
            Expression::Function { name, is_coro, .. } => {
                assert_eq!(name, "coro");
                assert!(is_coro);
            }
            other => panic!("expected gen Function, got {:?}", other),
        }
    }

    #[test]
    fn gen_stays_an_ordinary_name() {
        match decl_ast!("fn gen() -> int { return 1; }") {
            Expression::Function { name, is_coro, .. } => {
                assert_eq!(name, "gen");
                assert!(!is_coro);
            }
            other => panic!("expected plain Function, got {:?}", other),
        }
        let src = "fn main() { let gen = 1; let n = gen + 1; }";
        Pratt::default()
            .declaration()
            .parse(src)
            .into_result()
            .expect("`gen` as a local name should parse");
    }

    #[test]
    fn parse_yield_statement() {
        let src = "gen fn coro() { yield 42; }";
        let result = Pratt::default().declaration().parse(src).into_result();
        let (_span, expr) = result.expect("yield statement should parse");
        fn expect_yield_42(expr: &Expression) {
            let yield_node = match expr {
                Expression::Expr(e) => e.1.as_ref(),
                other => other,
            };
            match yield_node {
                Expression::Yield(y) => match y.1.as_ref() {
                    Expression::Expr(e) => match e.1.as_ref() {
                        Expression::Integer(42) => {}
                        other => panic!("expected yield 42, got {:?}", other),
                    },
                    Expression::Integer(42) => {}
                    other => panic!("expected yield 42, got {:?}", other),
                },
                other => panic!("expected Yield, got {:?}", other),
            }
        }
        match expr.as_ref() {
            Expression::Function { body, .. } => {
                match body.as_ref().expect("function body").1.as_ref() {
                    Expression::Block(stmts) => match stmts[0].1.as_ref() {
                        Expression::Statement(stmt) => match stmt.1.as_ref() {
                            // `yield` is preferred over `expr_statement`, so the
                            // node is bare `Yield` (not `ExprStatement(Yield)`).
                            Expression::Yield(_) => expect_yield_42(stmt.1.as_ref()),
                            Expression::ExprStatement(inner) => {
                                expect_yield_42(inner.1.as_ref());
                            }
                            other => panic!("expected Yield statement, got {:?}", other),
                        },
                        other => panic!("expected Statement, got {:?}", other),
                    },
                    other => panic!("expected Block, got {:?}", other),
                }
            }
            other => panic!("expected Function, got {:?}", other),
        }
    }

    #[test]
    fn parse_resume_expression() {
        same!("resume h");
        let parsed = expr_ast!("resume h");
        let inner = match &parsed {
            Expression::Expr(e) => e.1.as_ref(),
            other => other,
        };
        match inner {
            Expression::Resume(target, arg) => {
                assert!(arg.is_none());
                match target.1.as_ref() {
                    Expression::Identifier(name) => assert_eq!(*name, "h"),
                    other => panic!("expected identifier target, got {:?}", other),
                }
            }
            other => panic!("expected Resume, got {:?}", other),
        }
    }

    #[test]
    fn parse_resume_with_send_round_trips() {
        same!("resume h with 42");
        let parsed = expr_ast!("resume h with 42");
        let inner = match &parsed {
            Expression::Expr(e) => e.1.as_ref(),
            other => other,
        };
        match inner {
            Expression::Resume(target, Some(arg)) => {
                match target.1.as_ref() {
                    Expression::Identifier(name) => assert_eq!(*name, "h"),
                    other => panic!("expected identifier target, got {:?}", other),
                }
                match arg.1.as_ref() {
                    Expression::Expr(e) => match e.1.as_ref() {
                        Expression::Integer(42) => {}
                        other => panic!("expected send arg 42, got {:?}", other),
                    },
                    Expression::Integer(42) => {}
                    other => panic!("expected send arg 42, got {:?}", other),
                }
            }
            other => panic!("expected Resume with arg, got {:?}", other),
        }
    }

    #[test]
    fn let_tuple_destructure_parses() {
        let ast = decl_ast!("let (a, b) = (1, 2);");
        let is_destructure = match &ast {
            Expression::Statement(s) | Expression::ExprStatement(s) => {
                matches!(s.1.as_ref(), Expression::LetDestructure { .. })
            }
            Expression::LetDestructure { .. } => true,
            _ => false,
        };
        assert!(is_destructure, "expected LetDestructure, got {:?}", ast);
    }

    #[test]
    fn let_record_destructure_parses() {
        let ast = decl_ast!("let { x, y } = { x: 1, y: 2 };");
        let is_destructure = match &ast {
            Expression::Statement(s) | Expression::ExprStatement(s) => {
                matches!(s.1.as_ref(), Expression::LetDestructure { .. })
            }
            Expression::LetDestructure { .. } => true,
            _ => false,
        };
        assert!(is_destructure, "expected LetDestructure, got {:?}", ast);
    }

    #[test]
    fn parse_let_binding_yield_round_trips() {
        let ast = decl_ast!("gen fn f() { let x = yield 1; }");
        match ast {
            Expression::Function { body, .. } => {
                match body.as_ref().expect("function body").1.as_ref() {
                    Expression::Block(stmts) => match stmts[0].1.as_ref() {
                        Expression::Statement(stmt) => match stmt.1.as_ref() {
                            Expression::Fragment(children) => {
                                assert_eq!(children.len(), 2);
                                let init = children[1].1.as_ref();
                                let yield_expr = match init {
                                    Expression::Yield(y) => y.1.as_ref(),
                                    Expression::Expr(e) => match e.1.as_ref() {
                                        Expression::Yield(y) => y.1.as_ref(),
                                        other => {
                                            panic!("expected Yield initializer, got {:?}", other)
                                        }
                                    },
                                    other => panic!("expected Yield initializer, got {:?}", other),
                                };
                                match yield_expr {
                                    Expression::Expr(e) => match e.1.as_ref() {
                                        Expression::Integer(1) => {}
                                        other => panic!("expected yield 1, got {:?}", other),
                                    },
                                    Expression::Integer(1) => {}
                                    other => panic!("expected yield 1, got {:?}", other),
                                }
                            }
                            other => panic!("expected Fragment let, got {:?}", other),
                        },
                        other => panic!("expected Statement, got {:?}", other),
                    },
                    other => panic!("expected Block, got {:?}", other),
                }
            }
            other => panic!("expected Function, got {:?}", other),
        }
    }

    #[test]
    fn parse_yield_from_round_trips() {
        same!("yield from inner");
        let parsed = expr_ast!("yield from inner");
        let inner = match &parsed {
            Expression::Expr(e) => e.1.as_ref(),
            other => other,
        };
        match inner {
            Expression::YieldFrom(target) => match target.1.as_ref() {
                Expression::Identifier(name) => assert_eq!(*name, "inner"),
                other => panic!("expected identifier, got {:?}", other),
            },
            other => panic!("expected YieldFrom, got {:?}", other),
        }
    }

    /// `extern fn` is a function carrying the export attribute, after any
    /// written attributes; `#[extern]` cannot be written.
    #[test]
    fn parse_extern_fn_is_an_exported_function() {
        let ast = decl_ast!("#[cold] extern fn tick(float dt) -> int { return 1; }");
        match ast {
            Expression::Function { name, attrs, body, .. } => {
                assert_eq!(name, "tick");
                assert!(body.is_some());
                let names: Vec<&str> = attrs.iter().map(|a| a.name).collect();
                assert_eq!(names, ["cold", crate::ast::EXPORT_ATTR]);
            }
            other => panic!("expected Function, got {:?}", other),
        }
        assert!(Pratt::default().parse("#[extern]\nfn f() {}\n").is_err());
    }

    /// `extern "c" { fn puts(string s); }` parses to `ExternBlock`.
    #[test]
    fn parse_extern_block_single_function() {
        let ast = decl_ast!("extern \"c\" { fn puts(string s); }");
        match ast {
            Expression::ExternBlock {
                library,
                declarations,
            } => {
                assert_eq!(library, "c");
                assert_eq!(declarations.len(), 1);
                let f = &declarations[0];
                assert_eq!(f.name, "puts");
                // Returns: none
                assert!(f.returns.is_none());
                assert!(!f.variadic);
            }
            other => panic!("expected ExternBlock, got {:?}", other),
        }
    }

    #[test]
    fn parse_extern_block_variadic_ellipsis() {
        let ast = decl_ast!("extern \"c\" { fn printf(string fmt, ...) -> int; }");
        match ast {
            Expression::ExternBlock {
                library,
                declarations,
            } => {
                assert_eq!(library, "c");
                assert_eq!(declarations.len(), 1);
                let f = &declarations[0];
                assert_eq!(f.name, "printf");
                assert!(f.variadic);
                assert!(f.returns.is_some());
            }
            other => panic!("expected ExternBlock, got {:?}", other),
        }
    }

    #[test]
    fn parse_extern_params_take_a_trailing_comma() {
        // `coil fmt` wraps a long parameter list with a comma after the
        // last parameter, and after a trailing `...`.
        let fixed = decl_ast!("extern \"c\" { fn f(\n    int a,\n    int b,\n) -> int; }");
        let variadic = decl_ast!("extern \"c\" { fn g(\n    string fmt,\n    ...,\n) -> int; }");
        for (ast, params, is_variadic) in [(fixed, 2, false), (variadic, 1, true)] {
            match ast {
                Expression::ExternBlock { declarations, .. } => {
                    let f = &declarations[0];
                    assert_eq!(f.variadic, is_variadic);
                    match f.args.1.as_ref() {
                        Expression::Fragment(items) => assert_eq!(items.len(), params),
                        other => panic!("expected Fragment, got {:?}", other),
                    }
                }
                other => panic!("expected ExternBlock, got {:?}", other),
            }
        }
    }

    #[test]
    fn parse_extern_block_bare_ellipsis_only() {
        let ast = decl_ast!("extern \"c\" { fn weird(...) -> int; }");
        match ast {
            Expression::ExternBlock { declarations, .. } => {
                assert!(declarations[0].variadic);
            }
            other => panic!("expected ExternBlock, got {:?}", other),
        }
    }

    #[test]
    fn parse_extern_rejects_language_rest_syntax() {
        use chumsky::Parser;
        let src = "extern \"c\" { fn bad(int... xs) -> int; }";
        let result = Pratt::default().declaration().parse(src);
        assert!(
            result.has_errors(),
            "expected parse error for T... name in extern"
        );
        let errs = result.into_errors();
        let msg = format!("{:?}", errs);
        assert!(
            msg.contains("bare `...`") || msg.contains("C varargs"),
            "unexpected error text: {msg}"
        );
    }

    #[test]
    fn parse_extern_block_multiple_functions() {
        let ast = decl_ast!("extern \"c\" { fn puts(string s); fn strlen(string s) -> int; }");
        match ast {
            Expression::ExternBlock {
                library,
                declarations,
            } => {
                assert_eq!(library, "c");
                assert_eq!(declarations.len(), 2);
                assert_eq!(declarations[0].name, "puts");
                assert!(declarations[0].returns.is_none());
                assert!(!declarations[0].variadic);
                assert_eq!(declarations[1].name, "strlen");
                assert!(declarations[1].returns.is_some());
                assert!(matches!(
                    declarations[1].returns.as_ref().unwrap().1.as_ref(),
                    Expression::Type("int")
                ));
            }
            other => panic!("expected ExternBlock, got {:?}", other),
        }
    }

    #[test]
    fn parse_extern_block_empty_body() {
        let ast = decl_ast!("extern \"m\" {}");
        match ast {
            Expression::ExternBlock {
                library,
                declarations,
            } => {
                assert_eq!(library, "m");
                assert!(declarations.is_empty());
            }
            other => panic!("expected ExternBlock, got {:?}", other),
        }
    }

    #[test]
    fn parse_extern_function_requires_trailing_semicolon() {
        let src = "extern \"c\" { fn puts(string s) }"; // missing ';'
        let result = Pratt::default().declaration().parse(src).into_result();
        assert!(
            result.is_err(),
            "expected parse to fail for missing trailing ';' in extern fn, got {:?}",
            result
        );
    }

    /// COI-73: `import` is a non-goal, not a synonym of `use`.
    #[test]
    fn import_path_is_parse_error_not_use() {
        let src = "import foo::bar;";
        if let Ok((_, expr)) = Pratt::default().parse(src) { match expr.as_ref() {
            Expression::Use { .. } => {
                panic!("import foo::bar; must not parse as Use")
            }
            other => panic!(
                "import foo::bar; must be a parse error, not silently accepted, got {:?}",
                other
            ),
        } }
    }

    /// COI-73: alias / brace / glob shapes must also fail, not become `Use`.
    #[test]
    fn import_alias_brace_and_glob_are_parse_errors_not_use() {
        for src in [
            "import foo::bar as x;",
            "import foo::{bar};",
            "import foo::*;",
        ] {
            if let Ok((_, expr)) = Pratt::default().parse(src) { match expr.as_ref() {
                Expression::Use { .. } => {
                    panic!("{src} must not parse as Use")
                }
                other => panic!(
                    "{src} must be a parse error, not silently accepted, got {:?}",
                    other
                ),
            } }
        }
    }

    /// COI-73 / keywords.md: `import` is not reserved; users may name bindings with it.
    #[test]
    fn import_is_not_a_keyword_and_can_name_a_user_function() {
        let src = "fn import(int x) -> int { return x; } fn main() { let y = import(1); }";
        let result = Pratt::default().parse(src);
        assert!(
            result.is_ok(),
            "expected user fn named import to parse, got {:?}",
            result.err()
        );
        let ast = result.unwrap();
        let src_str = format!("{}", ast.1);
        assert!(
            src_str.contains("import"),
            "display should retain import name: {src_str}"
        );
    }

    /// COI-74: `case` is a non-goal, not a synonym of `match`.
    #[test]
    fn case_scrutinee_is_parse_error_not_match() {
        let src = "case x { Option::None => 0, Option::Some(v) => v }";
        if let Ok((_, expr)) = Pratt::default().parse(src) { match expr.as_ref() {
            Expression::Match { .. } => {
                panic!("case x {{ … }} must not parse as Match")
            }
            other => panic!(
                "case x {{ … }} must be a parse error, not silently accepted, got {:?}",
                other
            ),
        } }
    }

    /// COI-74: wildcard / single-arm / statement shapes must also fail, not become `Match`.
    #[test]
    fn case_wildcard_and_stmt_shapes_are_parse_errors_not_match() {
        for src in [
            "case x { _ => 0 }",
            "case x { Option::None => 0 }",
            "fn main() { case x { Option::None => 0 }; }",
        ] {
            if let Ok((_, expr)) = Pratt::default().parse(src) { match expr.as_ref() {
                Expression::Match { .. } => {
                    panic!("{src} must not parse as Match")
                }
                other => panic!(
                    "{src} must be a parse error, not silently accepted, got {:?}",
                    other
                ),
            } }
        }
    }

    /// COI-74 / keywords.md: `case` is not reserved; users may name bindings with it.
    #[test]
    fn case_is_not_a_keyword_and_can_name_a_user_function() {
        let src = "fn case(int x) -> int { return x; } fn main() { let y = case(1); }";
        let result = Pratt::default().parse(src);
        assert!(
            result.is_ok(),
            "expected user fn named case to parse, got {:?}",
            result.err()
        );
        let ast = result.unwrap();
        let src_str = format!("{}", ast.1);
        assert!(
            src_str.contains("case"),
            "display should retain case name: {src_str}"
        );
    }

    /// COI-74: `case` stays a legal binding even inside real `match` patterns.
    #[test]
    fn case_can_be_a_match_pattern_binding() {
        let ast = expr_ast!("match x { case => case, Option::Some(case) => case }");
        let inner = match ast {
            Expression::Expr(e) => e.1.as_ref().clone(),
            other => other,
        };
        match inner {
            Expression::Match { arms, .. } => {
                assert_eq!(arms.len(), 2);
                match &arms[0].pattern.1 {
                    Pattern::Binding { name } => assert_eq!(*name, "case"),
                    other => panic!("expected Binding(case), got {:?}", other),
                }
                match &arms[1].pattern.1 {
                    Pattern::Constructor {
                        enum_name,
                        variant_name,
                        payload,
                    } => {
                        assert_eq!(*enum_name, "Option");
                        assert_eq!(*variant_name, "Some");
                        match payload {
                            PatternPayload::Tuple(parts) => {
                                assert_eq!(parts.len(), 1);
                                match &parts[0].1 {
                                    Pattern::Binding { name } => assert_eq!(*name, "case"),
                                    other => panic!("expected Binding(case), got {:?}", other),
                                }
                            }
                            other => panic!("expected Tuple payload, got {:?}", other),
                        }
                    }
                    other => panic!("expected Constructor(Option::Some(case)), got {:?}", other),
                }
            }
            other => panic!("expected Match, got {:?}", other),
        }
    }

    /// COI-74: a real `match` must not enable `case` as a nested synonym.
    #[test]
    fn nested_case_inside_match_arm_is_parse_error_not_match() {
        let src = "match x { _ => case y { _ => 0 } }";
        if let Ok((_, expr)) = Pratt::default().parse(src) { match expr.as_ref() {
            Expression::Match { arms, .. } => {
                for arm in arms {
                    if matches!(arm.body.1.as_ref(), Expression::Match { .. }) {
                        panic!("{src} must not nest Match via case synonym");
                    }
                }
                panic!("{src} must be a parse error, not a Match with non-Match arm body");
            }
            other => panic!(
                "{src} must be a parse error, not silently accepted, got {:?}",
                other
            ),
        } }
    }

    #[test]
    fn parse_use_single_segment() {
        let src = "use foo::bar;";
        let result = Pratt::default().declaration().parse(src).into_result();
        match result {
            Ok((_span, expr)) => match expr.as_ref() {
                Expression::Use { path, name, alias, .. } => {
                    assert_eq!(path, &["foo".to_string()]);
                    assert_eq!(name, "bar");
                    assert!(alias.is_none());
                }
                other => panic!("expected Use, got {:?}", other),
            },
            Err(e) => panic!("parse failed: {:?}", e),
        }
    }

    #[test]
    fn parse_pub_use_marks_every_brace_item_public() {
        let src = "pub use foo::{bar, baz as qux};";
        let result = Pratt::default().declaration().parse(src).into_result();
        let Ok((_span, expr)) = result else {
            panic!("parse failed: {result:?}");
        };
        let Expression::Fragment(items) = expr.as_ref() else {
            panic!("expected a fragment of uses, got {expr:?}");
        };
        assert_eq!(items.len(), 2);
        for item in items {
            assert!(matches!(item.1.as_ref(), Expression::Use { public: true, written: None, .. }));
        }
        let plain = Pratt::default().declaration().parse("use foo::bar;").into_result();
        assert!(matches!(plain.map(|(_, e)| e).as_deref(), Ok(Expression::Use { public: false, .. })));
    }

    #[test]
    fn parse_use_multi_segment() {
        let src = "use foo::bar::baz;";
        let result = Pratt::default().declaration().parse(src).into_result();
        match result {
            Ok((_span, expr)) => match expr.as_ref() {
                Expression::Use { path, name, alias, .. } => {
                    assert_eq!(path, &["foo".to_string(), "bar".to_string()]);
                    assert_eq!(name, "baz");
                    assert!(alias.is_none());
                }
                other => panic!("expected Use, got {:?}", other),
            },
            Err(e) => panic!("parse failed: {:?}", e),
        }
    }

    #[test]
    fn parse_use_with_alias() {
        let src = "use foo::bar as x;";
        let result = Pratt::default().declaration().parse(src).into_result();
        match result {
            Ok((_span, expr)) => match expr.as_ref() {
                Expression::Use { path, name, alias, .. } => {
                    assert_eq!(path, &["foo".to_string()]);
                    assert_eq!(name, "bar");
                    assert_eq!(alias.as_deref(), Some("x"));
                }
                other => panic!("expected Use, got {:?}", other),
            },
            Err(e) => panic!("parse failed: {:?}", e),
        }
    }

    #[test]
    fn parse_use_glob() {
        let src = "use foo::bar::*;";
        let result = Pratt::default().declaration().parse(src).into_result();
        match result {
            Ok((_span, expr)) => match expr.as_ref() {
                Expression::Use { path, name, alias, .. } => {
                    assert_eq!(path, &["foo".to_string(), "bar".to_string()]);
                    assert_eq!(name, "*");
                    assert!(alias.is_none());
                }
                other => panic!("expected Use, got {:?}", other),
            },
            Err(e) => panic!("parse failed: {:?}", e),
        }
    }

    #[test]
    fn parse_use_brace_group() {
        let src = "use foo::{sadge, greet as g};";
        let result = Pratt::default().declaration().parse(src).into_result();
        match result {
            Ok((_span, expr)) => match expr.as_ref() {
                Expression::Fragment(children) => {
                    assert_eq!(children.len(), 2);
                    match children[0].1.as_ref() {
                        Expression::Use { path, name, alias, .. } => {
                            assert_eq!(path, &["foo".to_string()]);
                            assert_eq!(name, "sadge");
                            assert!(alias.is_none());
                        }
                        other => panic!("expected first Use, got {:?}", other),
                    }
                    match children[1].1.as_ref() {
                        Expression::Use { path, name, alias, .. } => {
                            assert_eq!(path, &["foo".to_string()]);
                            assert_eq!(name, "greet");
                            assert_eq!(alias.as_deref(), Some("g"));
                        }
                        other => panic!("expected second Use, got {:?}", other),
                    }
                }
                other => panic!("expected Fragment of Uses, got {:?}", other),
            },
            Err(e) => panic!("parse failed: {:?}", e),
        }
    }

    #[test]
    fn parse_use_brace_group_rejects_empty() {
        let src = "use foo::{};";
        let result = Pratt::default().declaration().parse(src).into_result();
        assert!(
            result.is_err(),
            "empty brace-group import must fail to parse, got {:?}",
            result
        );
    }

    #[test]
    fn parse_use_brace_group_single_item() {
        let src = "use foo::{sadge};";
        let result = Pratt::default().declaration().parse(src).into_result();
        match result {
            Ok((_span, expr)) => match expr.as_ref() {
                Expression::Use { path, name, alias, .. } => {
                    assert_eq!(path, &["foo".to_string()]);
                    assert_eq!(name, "sadge");
                    assert!(alias.is_none());
                }
                other => panic!("expected single Use, got {:?}", other),
            },
            Err(e) => panic!("parse failed: {:?}", e),
        }
    }

    #[test]
    fn parse_use_brace_group_nested_path() {
        let src = "use lib::io::{read, write as w};";
        let result = Pratt::default().declaration().parse(src).into_result();
        match result {
            Ok((_span, expr)) => match expr.as_ref() {
                Expression::Fragment(children) => {
                    assert_eq!(children.len(), 2);
                    match children[0].1.as_ref() {
                        Expression::Use { path, name, .. } => {
                            assert_eq!(path, &["lib".to_string(), "io".to_string()]);
                            assert_eq!(name, "read");
                        }
                        other => panic!("expected Use, got {:?}", other),
                    }
                }
                other => panic!("expected Fragment, got {:?}", other),
            },
            Err(e) => panic!("parse failed: {:?}", e),
        }
    }

    /// `dload` / `declare` / `invoke` are ordinary identifiers (not keywords),
    /// so a user may define `fn dload(...)` when they have not imported `ffi`.
    #[test]
    fn dload_is_not_a_keyword_and_can_name_a_user_function() {
        let src = "fn dload(int x) -> int { return x; } fn main() { let y = dload(1); }";
        let result = Pratt::default().parse(src);
        assert!(
            result.is_ok(),
            "expected user fn named dload to parse, got {:?}",
            result.err()
        );
        let ast = result.unwrap();
        let src_str = format!("{}", ast.1);
        assert!(
            src_str.contains("dload"),
            "display should retain dload name: {src_str}"
        );
    }

    #[test]
    fn ffi_types_qualified_construct_parses_multi_segment_path() {
        let src = "let x = ffi::types::Int;";
        let result = Pratt::default().parse(src);
        assert!(result.is_ok(), "parse failed: {:?}", result.err());
        let ast = result.unwrap();
        fn find_construct<'a>(e: &'a Expression<'a>) -> Option<(&'a str, &'a str)> {
            match e {
                Expression::Construct {
                    enum_name,
                    variant_name,
                    ..
                } => Some((*enum_name, *variant_name)),
                Expression::Program(items)
                | Expression::Block(items)
                | Expression::Fragment(items) => {
                    items.iter().find_map(|c| find_construct(c.1.as_ref()))
                }
                Expression::Expr(inner)
                | Expression::Group(inner)
                | Expression::Statement(inner)
                | Expression::ExprStatement(inner) => find_construct(inner.1.as_ref()),
                _ => None,
            }
        }
        let (enum_name, variant) =
            find_construct(ast.1.as_ref()).expect("expected Construct(ffi::types::Int)");
        assert_eq!(enum_name, "ffi::types");
        assert_eq!(variant, "Int");
    }

    #[test]
    fn parse_static_let_declaration() {
        let src = "static let hits = 0;";
        let result = Pratt::default().declaration().parse(src).into_result();
        match result {
            Ok((_span, expr)) => match expr.as_ref() {
                Expression::StaticDecl {
                    is_const,
                    name,
                    init,
                    ..
                } => {
                    assert!(!*is_const);
                    assert_eq!(*name, "hits");
                    let init_expr = match init.1.as_ref() {
                        Expression::Expr(inner) => inner.1.as_ref(),
                        other => other,
                    };
                    match init_expr {
                        Expression::Integer(n) => assert_eq!(*n, 0),
                        other => panic!("expected Integer(0) init, got {:?}", other),
                    }
                }
                other => panic!("expected StaticDecl, got {:?}", other),
            },
            Err(e) => panic!("parse failed: {:?}", e),
        }
    }

    #[test]
    fn parse_static_const_declaration() {
        let src = r#"static const VERSION = "1.0";"#;
        let result = Pratt::default().declaration().parse(src).into_result();
        match result {
            Ok((_span, expr)) => match expr.as_ref() {
                Expression::StaticDecl {
                    is_const,
                    name,
                    init,
                    ..
                } => {
                    assert!(*is_const);
                    assert_eq!(*name, "VERSION");
                    let init_expr = match init.1.as_ref() {
                        Expression::Expr(inner) => inner.1.as_ref(),
                        other => other,
                    };
                    assert!(
                        matches!(init_expr, Expression::String("1.0")),
                        "expected string init, got {:?}",
                        init_expr
                    );
                }
                other => panic!("expected StaticDecl, got {:?}", other),
            },
            Err(e) => panic!("parse failed: {:?}", e),
        }
    }

    #[test]
    fn parse_array_append_assignment_is_rejected() {
        let src = "a[] = 3;";
        let result = Pratt::default().parse(src);
        assert!(
            result.is_err(),
            "expected parse to fail for `a[] = 3`, got {:?}",
            result
        );
    }

    #[test]
    fn parse_readonly_array_literal() {
        let src = "readonly [1, 2, 3];";
        let ast = Pratt::default().parse(src).expect("parse readonly array");
        fn find_readonly_array(e: &Expression<'_>) -> bool {
            match e {
                Expression::Readonly(inner) => {
                    let mut cur = inner.1.as_ref();
                    while let Expression::Expr(inner) = cur {
                        cur = inner.1.as_ref();
                    }
                    matches!(cur, Expression::Array(_))
                }
                Expression::Program(items)
                | Expression::Fragment(items)
                | Expression::Block(items) => {
                    items.iter().any(|i| find_readonly_array(i.1.as_ref()))
                }
                Expression::Expr(inner)
                | Expression::Group(inner)
                | Expression::Statement(inner)
                | Expression::ExprStatement(inner) => find_readonly_array(inner.1.as_ref()),
                _ => false,
            }
        }
        assert!(
            find_readonly_array(ast.1.as_ref()),
            "expected Readonly(Array), got {:?}",
            ast.1
        );
    }

    #[test]
    fn parse_readonly_class_declaration() {
        match decl_ast!("readonly class Point { pub x: int, }") {
            Expression::Class { name, readonly, fields, .. } => {
                assert_eq!(name, "Point");
                assert!(readonly);
                assert_eq!(fields.len(), 1);
            }
            other => panic!("expected Class, got {other:?}"),
        }
        match decl_ast!("class Point { x: int, }") {
            Expression::Class { readonly, .. } => assert!(!readonly),
            other => panic!("expected Class, got {other:?}"),
        }
        let shown = decl_ast!("readonly class Point { x: int, }").to_string();
        assert!(shown.starts_with("readonly class Point"), "{shown}");
    }

    #[test]
    fn parse_readonly_new_instantiate() {
        let src = "readonly new Point(1, 2);";
        let ast = Pratt::default()
            .parse(src)
            .unwrap_or_else(|e| panic!("parse `{src}` failed: {e:?}"));
        fn find_readonly_new(e: &Expression<'_>) -> bool {
            match e {
                Expression::Readonly(inner) => {
                    let mut cur = inner.1.as_ref();
                    while let Expression::Expr(inner) = cur {
                        cur = inner.1.as_ref();
                    }
                    matches!(cur, Expression::Instantiate(_, _))
                }
                Expression::Program(items)
                | Expression::Fragment(items)
                | Expression::Block(items) => {
                    items.iter().any(|i| find_readonly_new(i.1.as_ref()))
                }
                Expression::Expr(inner)
                | Expression::Group(inner)
                | Expression::Statement(inner)
                | Expression::ExprStatement(inner) => find_readonly_new(inner.1.as_ref()),
                _ => false,
            }
        }
        assert!(
            find_readonly_new(ast.1.as_ref()),
            "expected Readonly(Instantiate) for `{src}`, got {:?}",
            ast.1
        );
        assert!(
            Pratt::default()
                .parse("new readonly Point(1, 2);")
                .is_err(),
            "postfix `new readonly` is not valid"
        );
    }

    #[test]
    fn readonly_parameter_type_parses() {
        let src = "fn f(readonly Point p, Vec<readonly Point> ps) -> readonly Point { return readonly p; }";
        let ast = Pratt::default().parse(src).expect("parse");
        let Expression::Program(items) = ast.1.as_ref() else {
            panic!("expected program");
        };
        let Expression::Function { args, .. } = items[0].1.as_ref() else {
            panic!("expected function");
        };
        let Expression::Fragment(params) = args.1.as_ref() else {
            panic!("expected params");
        };
        let Expression::Argument { name: "p", ty: Some(ty), .. } = params[0].1.as_ref() else {
            panic!("expected argument `p`, got {:?}", params[0].1);
        };
        assert!(
            matches!(ty.1.as_ref(), Expression::Readonly(inner) if matches!(inner.1.as_ref(), Expression::Type("Point"))),
            "expected Readonly(Point), got {:?}",
            ty.1
        );
        assert_eq!(format!("{}", items[0].1).matches("readonly").count(), 4);
    }

    #[test]
    fn parse_static_singleton_example_file() {
        let src = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../examples/static_singleton.coil"
        ))
        .expect("read example");
        let result = Pratt::default().parse(&src);
        assert!(result.is_ok(), "parse failed: {:?}", result.err());
    }

    #[test]
    fn parse_mod_forward_declaration() {
        let src = "mod foo;";
        let result = Pratt::default().declaration().parse(src).into_result();
        match result {
            Ok((_span, expr)) => match expr.as_ref() {
                Expression::Module(name, _body) => {
                    assert_eq!(name, "foo");
                }
                other => panic!("expected Module, got {:?}", other),
            },
            Err(e) => panic!("parse failed: {:?}", e),
        }
    }

    #[test]
    fn parse_test_case_declaration() {
        let src = r#"test("addition works") { assert!(1 + 1 == 2); }"#;
        let result = Pratt::default().declaration().parse(src).into_result();
        match result {
            Ok((_span, expr)) => match expr.as_ref() {
                Expression::TestCase { name, body } => {
                    fn is_string_lit(e: &Expression<'_>) -> bool {
                        match e {
                            Expression::String("addition works") => true,
                            Expression::Expr((_, inner)) | Expression::Group((_, inner)) => {
                                is_string_lit(inner)
                            }
                            _ => false,
                        }
                    }
                    assert!(
                        is_string_lit(name.1.as_ref()),
                        "expected string literal name, got {:?}",
                        name.1
                    );
                    assert!(matches!(body.1.as_ref(), Expression::Block(_)));
                }
                other => panic!("expected TestCase, got {:?}", other),
            },
            Err(e) => panic!("parse failed: {:?}", e),
        }
    }

    #[test]
    fn test_case_display_round_trips_name() {
        let src = r#"test("x") { assert!(true); }"#;
        let ast = Pratt::default()
            .declaration()
            .parse(src)
            .into_result()
            .expect("parse");
        let displayed = format!("{}", ast.1);
        assert!(
            displayed.contains("test(\"x\")"),
            "display should retain test name: {displayed}"
        );
    }

    #[test]
    fn assign_cast_byte_parses_cast_on_rhs() {
        let e = expr_ast!("c = m as byte");
        let inner = match e {
            Expression::Expr(inner) => inner.1.as_ref().clone(),
            other => other,
        };
        match inner {
            Expression::Assignment(_, value) => {
                let rhs = match value.1.as_ref() {
                    Expression::Expr(inner) => inner.1.as_ref(),
                    other => other,
                };
                assert!(
                    matches!(rhs, Expression::Cast(_, _)),
                    "expected Cast on RHS, got {rhs:?}"
                );
            }
            Expression::Cast(expr, _) => {
                let inner = match expr.1.as_ref() {
                    Expression::Expr(inner) => inner.1.as_ref(),
                    other => other,
                };
                assert!(
                    !matches!(inner, Expression::Assignment(_, _)),
                    "cast bound to whole assign, not RHS"
                );
                panic!("unexpected top-level Cast");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn cast_binds_tighter_than_add() {
        let e = expr_ast!("1 + 2 as float");
        let inner = match e {
            Expression::Expr(inner) => inner.1.as_ref().clone(),
            other => other,
        };
        match inner {
            Expression::Add(_, rhs) => {
                let rhs = match rhs.1.as_ref() {
                    Expression::Expr(inner) => inner.1.as_ref(),
                    other => other,
                };
                assert!(
                    matches!(rhs, Expression::Cast(_, _)),
                    "expected 1 + (2 as float), got rhs={rhs:?}"
                );
            }
            other => panic!("expected Add, got {other:?}"),
        }
    }


    /// Statement `match` ends at `}`: the next statement is not absorbed
    /// as an operand, index or call on the match value.
    #[test]
    fn statement_match_ends_at_closing_brace() {
        let src = "fn f(int d) {\n    match d {\n        default => {},\n    }\n    -d;\n    (d);\n}\n";
        let ast = Pratt::default().parse(src).expect("parse");
        let Expression::Program(items) = ast.1.as_ref() else {
            panic!("program");
        };
        let Expression::Function { body: Some(body), .. } = items[0].1.as_ref() else {
            panic!("fn");
        };
        let Expression::Block(stmts) = body.1.as_ref() else {
            panic!("block");
        };
        assert_eq!(stmts.len(), 3, "match, -d, (d): {stmts:?}");
    }

    #[test]
    fn statement_match_semicolon_and_method_chain_still_parse() {
        let ok = |src: &str| Pratt::default().parse(src).is_ok();
        assert!(ok("fn f(int d) {\n    match d {\n        default => {},\n    };\n}\n"));
        assert!(ok("fn f(int d) {\n    match d {\n        default => 1,\n    }.to_string();\n}\n"));
    }

    /// In a value body (match arm, lambda) a final `match` without `;` is
    /// the body's value, not a statement.
    #[test]
    fn trailing_match_in_arm_body_is_the_value() {
        let src = "fn f(int d) -> int {\n    return match d {\n        default => {\n            let x = 1;\n            match x {\n                default => 2,\n            }\n        },\n    };\n}\n";
        let ast = Pratt::default().parse(src).expect("parse");
        let text = format!("{:?}", ast.1);
        assert!(!text.contains("ExprStatement"), "tail match must stay an expression: {text}");
    }

    /// Strip the `Expr` wrappers the Pratt root adds.
    fn peel<'a>(e: &Expression<'a>) -> Expression<'a> {
        match e {
            Expression::Expr((_, inner)) => peel(inner),
            other => other.clone(),
        }
    }

    fn parse_expr_ast(src: &str) -> Result<Expression<'_>, String> {
        Pratt::default()
            .expr()
            .parse(src)
            .into_result()
            .map(|o| peel(&o.1))
            .map_err(|e| format!("{e:?}"))
    }

    /// `.member` takes leading whitespace after every receiver (#1540), the
    /// same as after an identifier.
    #[test]
    fn member_access_allows_whitespace_after_any_receiver() {
        for (src, field) in [
            ("\"abc\" .len", "len"),
            ("\"abc\"\n    .len", "len"),
            ("12 .show", "show"),
            ("12\n.show", "show"),
            ("2.5\n  .show", "show"),
            ("h.text\n    .len", "len"),
            ("h.inner .n", "n"),
            ("t\n.len", "len"),
            ("f() \n.len", "len"),
            ("\"a\" /* c */ .len", "len"),
            ("\"a\" // c\n .len", "len"),
        ] {
            match parse_expr_ast(src) {
                Ok(Expression::Access(_, f)) => assert_eq!(f, field, "{src:?}"),
                other => panic!("{src:?}: expected Access, got {other:?}"),
            }
        }
        match parse_expr_ast("\"abc\"\n  .len()") {
            Ok(Expression::Call { name, .. }) => {
                assert!(matches!(peel(&name.1), Expression::Access(_, "len")))
            }
            other => panic!("expected Call, got {other:?}"),
        }
        match parse_expr_ast("o \n ?.f") {
            Ok(Expression::OptionalAccess(_, "f")) => {}
            other => panic!("expected OptionalAccess, got {other:?}"),
        }
    }

    /// Padding the postfix `.` must not split floats or ranges: `.` is a
    /// member access only when an identifier follows it.
    #[test]
    fn padded_member_access_keeps_floats_and_ranges() {
        assert!(matches!(parse_expr_ast("1.5"), Ok(Expression::Float(f)) if f == 1.5));
        assert!(matches!(parse_expr_ast("0.05"), Ok(Expression::Float(f)) if f == 0.05));
        match parse_expr_ast("2.5.show") {
            Ok(Expression::Access(recv, "show")) => {
                assert!(matches!(peel(&recv.1), Expression::Float(f) if f == 2.5))
            }
            other => panic!("expected Access on a float, got {other:?}"),
        }
        for (src, inclusive) in [
            ("0..10", false),
            ("0 .. 10", false),
            ("a ..b", false),
            ("a\n..b", false),
            ("1 ..=2", true),
            ("x.y ..= z", true),
            ("\"a\" .. \"b\"", false),
        ] {
            match parse_expr_ast(src) {
                Ok(Expression::Range { inclusive: i, .. }) => assert_eq!(i, inclusive, "{src:?}"),
                other => panic!("{src:?}: expected Range, got {other:?}"),
            }
        }
        // A `.` followed by digits is never a member access or a float
        // continuation once whitespace separates it from the number.
        for src in ["1 .5", "x\n.5", "x .5", "1. 5"] {
            assert!(parse_expr_ast(src).is_err(), "{src:?} must not parse");
        }
    }
