//! JSON profiles for the audit protocol, context budgets, and CLI.
use serde_json::Value;
use std::fmt::Write;

#[derive(Clone, Copy, PartialEq)]
pub enum Profile {
    Compact,
    Line,
    Pretty,
}

pub fn encode(value: &Value, profile: Profile) -> String {
    let mut out = String::new();
    write_value(value, profile, 0, &mut out);
    out
}

fn string(value: &str, out: &mut String) {
    for c in serde_json::to_string(value)
        .expect("string serialization")
        .chars()
    {
        if c < '\u{7f}' {
            out.push(c);
        } else {
            for code in c.encode_utf16(&mut [0; 2]) {
                write!(out, "\\u{code:04x}").unwrap();
            }
        }
    }
}

fn number(n: &serde_json::Number) -> String {
    if !n.is_f64() {
        return n.to_string();
    }
    let f = n.as_f64().unwrap();
    let scientific = format!("{f:e}");
    let (mantissa, exponent) = scientific.split_once('e').unwrap();
    let exp: i32 = exponent.parse().unwrap();
    if !(-4..16).contains(&exp) {
        format!("{mantissa}e{exp:+03}")
    } else {
        let mut fixed = f.to_string();
        if !fixed.contains('.') {
            fixed.push_str(".0");
        }
        fixed
    }
}

fn layout(profile: Profile, depth: usize, out: &mut String) {
    if profile == Profile::Pretty {
        out.push('\n');
        out.extend(std::iter::repeat_n(' ', depth * 2));
    }
}

fn write_value(value: &Value, profile: Profile, depth: usize, out: &mut String) {
    match value {
        Value::Object(values) => {
            out.push('{');
            let mut sorted: Vec<_> = values.iter().collect();
            sorted.sort_unstable_by_key(|(key, _)| *key);
            for (i, (key, value)) in sorted.into_iter().enumerate() {
                if i != 0 {
                    out.push(',');
                    if profile == Profile::Line {
                        out.push(' ');
                    }
                }
                layout(profile, depth + 1, out);
                string(key, out);
                out.push(':');
                if profile != Profile::Compact {
                    out.push(' ');
                }
                write_value(value, profile, depth + 1, out);
            }
            if !values.is_empty() {
                layout(profile, depth, out);
            }
            out.push('}');
        }
        Value::Array(values) => {
            out.push('[');
            for (i, value) in values.iter().enumerate() {
                if i != 0 {
                    out.push(',');
                    if profile == Profile::Line {
                        out.push(' ');
                    }
                }
                layout(profile, depth + 1, out);
                write_value(value, profile, depth + 1, out);
            }
            if !values.is_empty() {
                layout(profile, depth, out);
            }
            out.push(']');
        }
        Value::String(value) => string(value, out),
        Value::Number(value) => out.push_str(&number(value)),
        _ => out.push_str(&value.to_string()),
    }
}

pub(crate) fn pretty_line(value: &Value) -> String {
    encode(value, Profile::Pretty) + "\n"
}

pub(crate) fn round6(n: f64) -> f64 {
    // Format the original binary float directly. Scaling by 1e6 first can
    // manufacture a tie by rounding the multiplication before the comparison.
    format!("{n:.6}").parse().unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn round6_matches_python_at_and_around_halfway_values() {
        let cases: [(f64, [f64; 3]); 8] = [
            (0.0078125, [0.007812, 0.007812, 0.007813]),
            (0.0234375, [0.023437, 0.023438, 0.023438]),
            (0.0000005, [0.0, 0.0, 0.000001]),
            (1.2345675, [1.234567, 1.234568, 1.234568]),
            (2.5555555, [2.555555, 2.555556, 2.555556]),
            (0.9999995, [0.999999, 1.0, 1.0]),
            (-0.0078125, [-0.007813, -0.007812, -0.007812]),
            (-0.0000005, [-0.000001, -0.0, -0.0]),
        ];
        for (value, expected) in cases {
            assert_eq!(
                [value.next_down(), value, value.next_up()].map(|n| round6(n).to_bits()),
                expected.map(f64::to_bits)
            );
        }
    }

    #[test]
    fn python_json_profiles() {
        let value = json!({"é": "😀\n\u{7f}", "a": [-0.0, 1.0, 1e-5, 1e16, 1e-4]});
        assert_eq!(
            encode(&value, Profile::Compact),
            r#"{"a":[-0.0,1.0,1e-05,1e+16,0.0001],"\u00e9":"\ud83d\ude00\n\u007f"}"#
        );
        assert_eq!(
            pretty_line(&json!({"b": true, "a": []})),
            "{\n  \"a\": [],\n  \"b\": true\n}\n"
        );
    }
}
