use serde_json::Value;

/// FNV-1a 64; stable across binary versions.
pub fn fp(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn canonical(v: &Value) -> Value {
    match v {
        Value::Object(m) => {
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort();
            Value::Object(
                keys.into_iter()
                    .map(|k| (k.clone(), canonical(&m[k])))
                    .collect(),
            )
        }
        Value::Array(a) => Value::Array(a.iter().map(canonical).collect()),
        other => other.clone(),
    }
}

/// Bash: the command without trailing whitespace; otherwise canonical JSON
/// (sorted keys) of the input.
pub fn norm_cmd(tool: &str, input: &Value) -> String {
    if tool == "Bash" {
        if let Some(c) = input.get("command").and_then(Value::as_str) {
            return c.trim_end().to_string();
        }
    }
    canonical(input).to_string()
}

fn mask_tmp(s: &str) -> String {
    const PREFIXES: [&str; 3] = ["/private/tmp/", "/var/folders/", "/tmp/"];
    let mut out = String::new();
    let mut i = 0;
    while i < s.len() {
        let rest = &s[i..];
        if PREFIXES.iter().any(|p| rest.starts_with(p)) {
            out.push_str("<tmp>");
            i += rest.find(char::is_whitespace).unwrap_or(rest.len());
        } else {
            let c = rest.chars().next().unwrap();
            out.push(c);
            i += c.len_utf8();
        }
    }
    out
}

/// Mask volatile parts: tmp paths -> `<tmp>`, hex runs of 8+ -> `#h`,
/// remaining digit runs -> `#`.
pub fn norm_text(s: &str) -> String {
    let s = mask_tmp(s);
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c.is_ascii_alphanumeric() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_alphanumeric() {
                i += 1;
            }
            let word = &chars[start..i];
            if word.len() >= 8 && word.iter().all(|c| c.is_ascii_hexdigit()) {
                out.push_str("#h");
            } else {
                let mut prev_digit = false;
                for &w in word {
                    if w.is_ascii_digit() {
                        if !prev_digit {
                            out.push('#');
                        }
                        prev_digit = true;
                    } else {
                        out.push(w);
                        prev_digit = false;
                    }
                }
            }
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn fp_is_stable() {
        assert_eq!(fp("abc"), 0xe71fa2190541574b);
    }

    #[test]
    fn norm_text_masks_numbers_hex_tmp() {
        assert_eq!(
            norm_text("error at line 42 in /tmp/x7/a.rs id deadbeef01"),
            "error at line # in <tmp> id #h"
        );
    }

    #[test]
    fn norm_cmd_canonical_json_order() {
        let a = norm_cmd("Edit", &json!({"b":1,"a":2}));
        let b = norm_cmd("Edit", &json!({"a":2,"b":1}));
        assert_eq!(a, b);
        assert_eq!(norm_cmd("Bash", &json!({"command":"ls  \n"})), "ls");
    }
}
