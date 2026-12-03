//! Helpers for loosely typed values (records, parameters, test
//! expectations), with the Go version's comparison rules: two values are
//! the same when they print the same (`fmt.Sprint`), so `3` equals `"3"`.

use serde_json::{Number, Value};

/// Prints a value the way Go's `fmt.Sprint` printed the Go equivalent:
/// text without quotes, lists as `[1 3]`, maps as `map[k:v]`, null as `<nil>`.
pub(crate) fn sprint(v: &Value) -> String {
    let mut out = String::new();
    write(v, &mut out);
    out
}

/// `sprint` of an optional value (a missing record field prints `<nil>`).
pub(crate) fn sprint_opt(v: Option<&Value>) -> String {
    v.map_or_else(|| "<nil>".to_string(), sprint)
}

fn write(v: &Value, out: &mut String) {
    match v {
        Value::Null => out.push_str("<nil>"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&number_text(n)),
        Value::String(s) => out.push_str(s),
        Value::Array(items) => {
            out.push('[');
            for (i, x) in items.iter().enumerate() {
                if i > 0 {
                    out.push(' ');
                }
                write(x, out);
            }
            out.push(']');
        }
        Value::Object(m) => {
            out.push_str("map[");
            for (i, (k, x)) in m.iter().enumerate() {
                if i > 0 {
                    out.push(' ');
                }
                out.push_str(k);
                out.push(':');
                write(x, out);
            }
            out.push(']');
        }
    }
}

fn number_text(n: &Number) -> String {
    if let Some(i) = n.as_i64() {
        i.to_string()
    } else if let Some(u) = n.as_u64() {
        u.to_string()
    } else {
        go_float(n.as_f64().unwrap_or(0.0))
    }
}

/// Go's `%v` for a float64: shortest digits, exponent form below 1e-4 and
/// from 1e6 up (`1e+06`).
pub(crate) fn go_float(f: f64) -> String {
    if f.is_nan() {
        return "NaN".into();
    }
    if f.is_infinite() {
        return if f > 0.0 { "+Inf" } else { "-Inf" }.into();
    }
    if f == 0.0 {
        return if f.is_sign_negative() { "-0" } else { "0" }.into();
    }
    let sci = format!("{:e}", f.abs()); // shortest digits, e.g. "1.2345e6"
    let (mant, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let digits: String = mant.chars().filter(|c| *c != '.').collect();
    let mut out = String::new();
    if f < 0.0 {
        out.push('-');
    }
    if !(-4..6).contains(&exp) {
        out.push_str(&digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        out.push_str(&format!("e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs()));
    } else if exp < 0 {
        out.push_str("0.");
        out.push_str(&"0".repeat((-exp - 1) as usize));
        out.push_str(&digits);
    } else {
        let int_len = exp as usize + 1;
        if digits.len() <= int_len {
            out.push_str(&digits);
            out.push_str(&"0".repeat(int_len - digits.len()));
        } else {
            out.push_str(&digits[..int_len]);
            out.push('.');
            out.push_str(&digits[int_len..]);
        }
    }
    out
}

/// Whether two values print the same (the Go version's `same`).
pub(crate) fn same(want: &Value, got: Option<&Value>) -> bool {
    sprint(want) == sprint_opt(got)
}

/// A JSON number from a float (non-finite becomes null).
pub(crate) fn float(x: f64) -> Value {
    Number::from_f64(x).map_or(Value::Null, Value::Number)
}

/// Whole floats become integers, so JSON shows `100`, not `100.0`.
pub(crate) fn normalize_number(v: &Value) -> Value {
    if let Value::Number(n) = v
        && !n.is_i64()
        && !n.is_u64()
        && let Some(x) = n.as_f64()
        && x == x.trunc()
        && x.abs() < 1e15
    {
        return Value::from(x as i64);
    }
    v.clone()
}

/// Reads a value as an integer: integers, whole floats, and decimal text.
pub fn as_int(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i)
            } else if n.is_u64() {
                None
            } else {
                let x = n.as_f64()?;
                (x == x.trunc() && x.abs() < 9.2e18).then_some(x as i64)
            }
        }
        Value::String(s) => s.parse().ok(),
        _ => None,
    }
}

/// Whether `v` prints like one of `list`.
pub(crate) fn in_list(v: &Value, list: &[Value]) -> bool {
    let s = sprint(v);
    list.iter().any(|a| sprint(a) == s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn prints_like_go() {
        assert_eq!(sprint(&json!([1, 3])), "[1 3]");
        assert_eq!(sprint(&json!(["B3", "n78"])), "[B3 n78]");
        assert_eq!(sprint(&json!({"b": 2, "a": "x"})), "map[a:x b:2]");
        assert_eq!(sprint(&Value::Null), "<nil>");
        for (f, want) in [
            (1.4, "1.4"),
            (-23.5, "-23.5"),
            (100.0, "100"),
            (123456.5, "123456.5"),
            (1e6, "1e+06"),
            (1234567.0, "1.234567e+06"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
        ] {
            assert_eq!(go_float(f), want, "{f}");
        }
    }

    #[test]
    fn numbers() {
        assert_eq!(normalize_number(&json!(100.0)), json!(100));
        assert_eq!(normalize_number(&json!(1.5)), json!(1.5));
        assert_eq!(as_int(&json!(3)), Some(3));
        assert_eq!(as_int(&json!(3.0)), Some(3));
        assert_eq!(as_int(&json!(3.5)), None);
        assert_eq!(as_int(&json!("-2")), Some(-2));
        assert_eq!(as_int(&json!("x")), None);
        assert!(same(&json!(3), Some(&json!("3"))));
        assert!(!same(&json!(3), None));
    }
}
