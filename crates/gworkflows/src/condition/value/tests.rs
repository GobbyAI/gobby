use serde_json::{Value as JsonValue, json};

use super::ValueErrorKind as Error;
use super::*;

fn check(actual: Result<Value>, expected: JsonValue) {
    assert_eq!(actual.expect("expected a value").to_json(), expected);
}

fn error_kind<T>(actual: Result<T>, expected: Error) {
    assert_eq!(actual.err().map(|error| error.kind), Some(expected));
}

fn dict(entries: impl IntoIterator<Item = (Value, Value)>) -> Value {
    let mut dict = Dict::new();
    for (key, value) in entries {
        dict.insert(key, value).unwrap();
    }
    Value::Dict(dict)
}

// Values and error classifications measured with the worktree's CPython 3.14.3.
#[test]
fn python_truth_and_identity() {
    for (value, expected) in [
        (Value::List(vec![]), false),
        (Value::Float(f64::NAN), true),
        (Value::Float(-0.0), false),
        (Value::Complex { re: 0.0, im: 2.0 }, true),
    ] {
        assert_eq!(truthy(&value), expected);
        check(Ok(r#not(&value)), json!(!expected));
    }
    assert!(is_identical(&Value::None, &Value::None));
    assert!(is_identical(&Value::Bool(true), &Value::Bool(true)));
    for (value, expected) in [(-5, true), (256, true), (257, false)] {
        assert_eq!(is_identical(&int(value), &int(value)), expected);
    }
    let generator = Value::Opaque(OpaqueKind::generator());
    assert!(py_eq(&generator, &generator.clone()).unwrap());
    assert!(!py_eq(&generator, &Value::Opaque(OpaqueKind::generator())).unwrap());
}

#[test]
fn python_numeric_comparison_is_exact() {
    let integer = int(9_007_199_254_740_993_u64);
    let float = Value::Float(9_007_199_254_740_992.0);
    assert!(!py_eq(&integer, &float).unwrap());
    assert!(compare(CmpOp::Gt, &integer, &float).unwrap());
    assert!(compare(CmpOp::Le, &float, &integer).unwrap());
    assert!(compare(CmpOp::Ge, &int(7), &int(7)).unwrap());
    let nan = Value::Float(f64::NAN);
    assert!(!py_eq(&nan, &nan).unwrap());
    for op in [CmpOp::Lt, CmpOp::Le, CmpOp::Gt, CmpOp::Ge] {
        assert!(!compare(op, &nan, &int(0)).unwrap());
    }
    let one = Value::Complex { re: 1.0, im: 0.0 };
    assert!(py_eq(&one, &Value::Bool(true)).unwrap());
    error_kind(compare(CmpOp::Lt, &one, &int(2)), Error::TypeError);
    let tuple = Value::Tuple(vec![int(1)]);
    let list = Value::List(vec![int(1)]);
    assert!(!py_eq(&tuple, &list).unwrap());
    error_kind(compare(CmpOp::Lt, &list, &tuple), Error::TypeError);
    assert!(
        compare(
            CmpOp::Lt,
            &Value::Tuple(vec![int(1), int(2)]),
            &Value::Tuple(vec![int(1), int(3)])
        )
        .unwrap()
    );
}

#[test]
fn python_arithmetic_preserves_types_and_bounds() {
    let yes = Value::Bool(true);
    check(pos(&yes), json!(1));
    check(neg(&yes), json!(-1));
    check(add(&yes, &yes), json!(2));
    check(
        add(&int(9_007_199_254_740_993_u64), &int(1)),
        json!(9_007_199_254_740_994_u64),
    );
    check(add(&string("a"), &string("é")), json!("aé"));
    check(
        add(
            &Value::Bytes(b"a".as_slice().into()),
            &Value::Bytes(b"b".as_slice().into()),
        ),
        json!({"$python":"bytes", "value":[97, 98]}),
    );
    check(
        add(&Value::List(vec![int(1)]), &Value::List(vec![int(2)])),
        json!([1, 2]),
    );
    check(
        add(&Value::Tuple(vec![int(1)]), &Value::Tuple(vec![int(2)])),
        json!({"$python":"tuple", "value":[1, 2]}),
    );
    check(floordiv(&int(7), &int(-3)), json!(-3));
    check(modulo(&int(7), &int(-3)), json!(-2));
    let a = Value::Complex { re: 1.0, im: 2.0 };
    let b = Value::Complex { re: 3.0, im: -4.0 };
    check(
        add(&a, &b),
        json!({"$python":"complex", "real":4.0, "imag":-2.0}),
    );
    check(
        sub(&a, &b),
        json!({"$python":"complex", "real":-2.0, "imag":6.0}),
    );
    error_kind(floordiv(&a, &int(2)), Error::TypeError);
    error_kind(modulo(&a, &int(2)), Error::TypeError);
    error_kind(floordiv(&int(7), &int(0)), Error::ZeroDivisionError);
    error_kind(
        modulo(&Value::Float(1.0), &Value::Float(-0.0)),
        Error::ZeroDivisionError,
    );
    error_kind(
        add(&int(BigInt::from(10).pow(400)), &Value::Float(0.0)),
        Error::OverflowError,
    );
    let huge = int(BigInt::from(10).pow(400));
    error_kind(add(&huge, &string("x")), Error::TypeError);
    error_kind(floordiv(&huge, &Value::List(vec![])), Error::TypeError);
}

#[test]
fn python_float_divmod_rounding_and_signed_zero() {
    for (a, b, quotient, remainder) in [
        (-0.0, 3.0, -0.0, 0.0),
        (1.0, f64::NEG_INFINITY, -1.0, f64::NEG_INFINITY),
        (f64::INFINITY, 1.0, f64::NAN, f64::NAN),
    ] {
        for (value, expected) in [
            (floordiv(&Value::Float(a), &Value::Float(b)), quotient),
            (modulo(&Value::Float(a), &Value::Float(b)), remainder),
        ] {
            let Value::Float(value) = value.unwrap() else {
                panic!("expected float")
            };
            assert!(if expected.is_nan() {
                value.is_nan()
            } else {
                value.to_bits() == expected.to_bits()
            });
        }
    }
}

#[test]
fn python_lookup_and_membership() {
    let bytes = Value::Bytes(b"hi".as_slice().into());
    check(subscript(&bytes, &Value::Bool(true)), json!(105));
    check(subscript(&string("é🙂"), &int(-1)), json!("🙂"));
    check(
        subscript(&Value::Tuple(vec![int(1), int(2)]), &int(-1)),
        json!(2),
    );
    let list = Value::List(vec![int(0)]);
    error_kind(
        subscript(&list, &int(BigInt::from(10).pow(30))),
        Error::IndexError,
    );
    error_kind(subscript(&list, &Value::Float(1.0)), Error::TypeError);
    assert!(contains(&string("🙂"), &string("é🙂")).unwrap());
    error_kind(contains(&int(0), &string("abc")), Error::TypeError);
    error_kind(contains(&int(256), &bytes), Error::ValueError);
    assert!(contains(&string("x"), &Value::List(vec![string("x")])).unwrap());
    let table = dict([(int(1), int(2)), (string("x"), int(1))]);
    assert!(contains(&Value::Bool(true), &table).unwrap());
    check(attribute(&table, "x"), json!(1));
    error_kind(subscript(&table, &int(3)), Error::KeyError);
    error_kind(subscript(&table, &Value::List(vec![])), Error::TypeError);
    error_kind(attribute(&table, "y"), Error::KeyError);
    error_kind(attribute(&table, "__class__"), Error::Unsupported);
    check(attribute(&Value::Bool(true), "numerator"), json!(1));
    check(attribute(&int(7), "denominator"), json!(1));
    check(attribute(&int(-4), "imag"), json!(0));
    check(
        attribute(&Value::Complex { re: 0.0, im: 2.0 }, "imag"),
        json!(2.0),
    );
}

#[test]
fn python_dict_equality_order_and_views() {
    let a = dict([(int(1), Value::Bool(true)), (string("b"), int(2))]);
    let b = dict([
        (string("b"), int(2)),
        (Value::Bool(true), Value::Float(1.0)),
    ]);
    assert!(py_eq(&a, &b).unwrap());
    let view = |dict: &Value, method: &str| call_method(dict, method, vec![]).unwrap();
    assert!(py_eq(&view(&a, "keys"), &view(&b, "keys")).unwrap());
    assert!(!py_eq(&view(&a, "values"), &view(&a, "values")).unwrap());
    assert!(
        compare(
            CmpOp::Lt,
            &view(&dict([(int(1), int(9))]), "keys"),
            &view(&a, "keys")
        )
        .unwrap()
    );
    let empty_item = dict([(int(1), Value::List(vec![]))]);
    let items = view(&empty_item, "items");
    assert!(py_eq(&items, &view(&empty_item, "items")).unwrap());
    let tuple_keys = view(
        &dict([(Value::Tuple(vec![int(1), int(2)]), int(1))]),
        "keys",
    );
    error_kind(py_eq(&items, &tuple_keys), Error::TypeError);
    assert!(!py_eq(&tuple_keys, &items).unwrap());
    error_kind(
        contains(&tuple_keys, &Value::List(vec![items.clone()])),
        Error::TypeError,
    );
    error_kind(
        call_method(&Value::List(vec![items]), "count", vec![tuple_keys]),
        Error::TypeError,
    );
    assert!(
        compare(
            CmpOp::Le,
            &view(&empty_item, "items"),
            &view(&empty_item, "items")
        )
        .unwrap()
    );
    check(call_method(&a, "get", vec![Value::Bool(true)]), json!(true));
    check(
        call_method(&a, "get", vec![string("absent"), string("fallback")]),
        json!("fallback"),
    );
    error_kind(
        call_method(&a, "get", vec![Value::List(vec![])]),
        Error::TypeError,
    );
}

#[test]
fn python_safe_text_and_list_methods() {
    for (text, method, args, want) in [
        ("\u{1c}é  ", "strip", vec![], json!("é")),
        ("aaβa", "lstrip", vec![string("a")], json!("βa")),
        ("aaβa", "rstrip", vec![string("a")], json!("aaβ")),
        (
            "Σa AΣ\u{345} AΣA",
            "lower",
            vec![],
            json!("σa aς\u{345} aσa"),
        ),
        ("Straße ﬃ", "upper", vec![], json!("STRASSE FFI")),
        ("a\u{1c}b", "split", vec![], json!(["a", "b"])),
        (
            "  a  b  ",
            "split",
            vec![Value::None, int(1)],
            json!(["a", "b  "]),
        ),
        (
            "a,,b",
            "split",
            vec![string(","), int(1)],
            json!(["a", ",b"]),
        ),
        (
            "é🙂",
            "startswith",
            vec![Value::Tuple(vec![string("x"), string("🙂")]), int(1)],
            json!(true),
        ),
        (
            "x🙂y",
            "endswith",
            vec![string("🙂"), int(1), int(2)],
            json!(true),
        ),
        ("a", "startswith", vec![string(""), int(2)], json!(false)),
        (
            "a",
            "endswith",
            vec![Value::Tuple(vec![string("a"), int(1)])],
            json!(true),
        ),
        (
            "a:x:y",
            "partition",
            vec![string(":")],
            json!({"$python":"tuple", "value":["a", ":", "x:y"]}),
        ),
        (
            "a:x:y",
            "rpartition",
            vec![string(":")],
            json!({"$python":"tuple", "value":["a:x", ":", "y"]}),
        ),
    ] {
        check(call_method(&string(text), method, args), want);
    }
    error_kind(
        call_method(
            &string("a"),
            "startswith",
            vec![Value::Tuple(vec![int(1), string("a")])],
        ),
        Error::TypeError,
    );
    error_kind(
        call_method(&string("a"), "partition", vec![string("")]),
        Error::ValueError,
    );
    error_kind(
        call_method(&string("a"), "split", vec![string("")]),
        Error::ValueError,
    );
    let list = Value::List(vec![Value::Bool(true), int(1), Value::Float(1.0), int(2)]);
    check(call_method(&list, "count", vec![int(1)]), json!(3));
    let list = Value::List(vec![int(1), int(2), int(1)]);
    check(call_method(&list, "index", vec![int(1), int(-2)]), json!(2));
    error_kind(call_method(&list, "index", vec![int(3)]), Error::ValueError);
    error_kind(
        call_method(&Value::Tuple(vec![int(1)]), "count", vec![int(1)]),
        Error::Unsupported,
    );
}

#[test]
fn python_builtins_and_integer_parsing() {
    for (builtin, args, keywords, expected) in [
        (Builtin::Len, vec![string("é🙂")], vec![], json!(2)),
        (Builtin::Bool, vec![], vec![], json!(false)),
        (Builtin::Int, vec![string("  +١_٢  ")], vec![], json!(12)),
        (
            Builtin::Int,
            vec![string("0x_Ff")],
            vec![("base".into(), int(0))],
            json!(255),
        ),
        (Builtin::Int, vec![string("٠b١"), int(0)], vec![], json!(1)),
        (Builtin::Int, vec![Value::Float(-3.8)], vec![], json!(-3)),
        (
            Builtin::List,
            vec![Value::Bytes(b"AZ".as_slice().into())],
            vec![],
            json!([65, 90]),
        ),
        (
            Builtin::Isinstance,
            vec![Value::Bool(true), Value::Builtin(Builtin::Int)],
            vec![],
            json!(true),
        ),
        (
            Builtin::Isinstance,
            vec![
                int(0),
                Value::Tuple(vec![Value::Builtin(Builtin::Int), int(1)]),
            ],
            vec![],
            json!(true),
        ),
    ] {
        check(call_builtin(builtin, args, keywords), expected);
    }
    let decimal = "9".repeat(4300);
    let parsed = call_builtin(Builtin::Int, vec![string(decimal.as_str())], vec![]).unwrap();
    let Value::Int(integer) = &parsed else {
        panic!("expected int")
    };
    assert_eq!(integer.bits(), 14_285);
    check(modulo(&string("%r"), &parsed), json!(decimal));
    let pairs = Value::List(vec![
        Value::Tuple(vec![int(1), string("a")]),
        Value::Tuple(vec![Value::Bool(true), string("b")]),
    ]);
    check(
        call_builtin(Builtin::Dict, vec![pairs], vec![("x".into(), int(1))]),
        json!({"$python":"dict", "entries":[[1,"b"],["x",1]]}),
    );
    for (builtin, args, expected) in [
        (Builtin::Int, vec![string("010"), int(0)], Error::ValueError),
        (
            Builtin::Int,
            vec![string("9".repeat(4301))],
            Error::ValueError,
        ),
        (
            Builtin::Int,
            vec![Value::Float(f64::NAN)],
            Error::ValueError,
        ),
        (
            Builtin::Int,
            vec![Value::Float(f64::INFINITY)],
            Error::OverflowError,
        ),
        (Builtin::Len, vec![int(1)], Error::TypeError),
        (Builtin::List, vec![int(3)], Error::TypeError),
        (
            Builtin::Isinstance,
            vec![
                int(0),
                Value::Tuple(vec![Value::Builtin(Builtin::Str), int(1)]),
            ],
            Error::TypeError,
        ),
        (
            Builtin::Dict,
            vec![Value::List(vec![Value::List(vec![int(1)])])],
            Error::ValueError,
        ),
    ] {
        error_kind(call_builtin(builtin, args, vec![]), expected);
    }
}

#[test]
fn python_string_and_percent_formatting() {
    for (value, expected) in [
        (Value::Float(1e16), "1e+16"),
        (Value::Float(1e15), "1000000000000000.0"),
        (Value::Float(-1e-5), "-1e-05"),
        (Value::Float(-0.0), "-0.0"),
        (Value::Complex { re: -0.0, im: -0.0 }, "(-0-0j)"),
        (Value::Complex { re: 0.0, im: 2.0 }, "2j"),
        (Value::Complex { re: 1.0, im: 2.0 }, "(1+2j)"),
        (Value::Tuple(vec![string("a")]), "('a',)"),
        (
            Value::Bytes([0xc3, 0xa9].as_slice().into()),
            "b'\\xc3\\xa9'",
        ),
    ] {
        check(
            call_builtin(Builtin::Str, vec![value], vec![]),
            json!(expected),
        );
    }
    error_kind(
        modulo(&string("%r"), &int(BigInt::from(10).pow(4300))),
        Error::ValueError,
    );
    for (template, operand, expected) in [
        (
            "%s %r %d %i %%",
            Value::Tuple(vec![
                string("é"),
                string("hi"),
                Value::Float(-3.9),
                Value::Bool(true),
            ]),
            "é 'hi' -3 1 %",
        ),
        ("%+06d", int(-12), "-00012"),
        ("%08.4d", int(-3), "-0000003"),
        ("%.2s", string("é🙂z"), "é🙂"),
        ("%r", string("\0\u{378}🙂"), "'\\x00\\u0378🙂'"),
        ("%(x)d", dict([(string("x"), int(1))]), "1"),
        ("%%", Value::Tuple(vec![]), "%"),
    ] {
        check(modulo(&string(template), &operand), json!(expected));
    }
    error_kind(modulo(&string("%"), &int(2)), Error::ValueError);
    error_kind(modulo(&string("%s %s"), &int(2)), Error::TypeError);
    error_kind(modulo(&string("%d"), &string("3")), Error::TypeError);
    error_kind(modulo(&string("%f"), &int(1)), Error::Unsupported);
    error_kind(
        modulo(
            &string("%.*s"),
            &Value::Tuple(vec![int(-(1_i64 << 40)), string("x")]),
        ),
        Error::OverflowError,
    );
    error_kind(
        modulo(&string("%999999999999999999999s"), &string("x")),
        Error::ValueError,
    );
}

#[test]
fn json_ingress_preserves_raw_integer_tokens_and_key_order() {
    let raw = Value::from_raw_json(r#"{"z":18446744073709551617,"a":1,"z":18446744073709551618}"#)
        .unwrap();
    check(
        subscript(&raw, &string("z")),
        json!({"$python":"int", "value":"18446744073709551618"}),
    );
    check(
        call_builtin(Builtin::List, vec![raw], vec![]),
        json!(["z", "a"]),
    );
    check(
        Ok(Value::from_json(&json!([null, true, 1.0, "x"]))),
        json!([null, true, 1.0, "x"]),
    );
    assert_eq!(
        Value::Float(f64::NAN).to_json(),
        json!({"$python":"float", "value":"nan"})
    );
    assert_eq!(format!("{:?}", string("synthetic-private-sentinel")), "Str");
    fn require_send_and_sync<T: Send + Sync>() {}
    require_send_and_sync::<Value>();
}

const SMALL_STACK: usize = 256 * 1024;

fn on_stack(work: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(SMALL_STACK)
        .spawn(work)
        .expect("spawn")
        .join()
        .expect("join");
}

fn nested_json_text(depth: usize, start_with_list: bool) -> String {
    (0..depth).fold("null".to_owned(), |inner, level| {
        if (level % 2 == 0) == start_with_list {
            format!("[{inner}]")
        } else {
            format!("{{\"item\":{inner}}}")
        }
    })
}

#[test]
fn json_value_depth_at_limit_round_trips_on_small_stack() {
    on_stack(|| {
        for start_with_list in [true, false] {
            let source = nested_json_text(128, start_with_list);
            let value = Value::from_raw_json(&source).expect("depth 128 is admitted");
            let cloned = value.clone();
            let projected = cloned.to_json();
            let mut node = &projected;
            for level in (0..128).rev() {
                node = if (level % 2 == 0) == start_with_list {
                    let items = node.as_array().expect("list");
                    assert_eq!(items.len(), 1);
                    &items[0]
                } else {
                    let entries = node.as_object().expect("dict");
                    assert_eq!(entries.len(), 1);
                    &entries["item"]
                };
            }
            assert!(node.is_null());
            drop(projected);
            drop(cloned);
            drop(value);
        }
    });
}

#[test]
fn json_value_depth_raw_refuses_above_limit() {
    on_stack(|| {
        for start_with_list in [true, false] {
            let source = nested_json_text(129, start_with_list);
            assert!(Value::from_raw_json(&source).is_err());
        }
    });
}

#[test]
fn json_value_depth_dom_refuses_above_limit() {
    on_stack(|| {
        for start_with_list in [true, false] {
            let dom = (0..129).fold(JsonValue::Null, |inner, level| {
                if (level % 2 == 0) == start_with_list {
                    JsonValue::Array(vec![inner])
                } else {
                    JsonValue::Object(std::iter::once(("item".to_owned(), inner)).collect())
                }
            });
            assert!(Value::from_json(&dom).is_err());
        }
    });
}
