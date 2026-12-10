//! Escaping-safe JSONPath encoding shared by every crate, so the miner (path
//! producer) and the runtime (path consumer) can never disagree on how a
//! `$`-path parses.

/// One step of a JSON path: an object key or an array index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathSegment {
    Key(String),
    Index(usize),
}

/// Encode segments into the canonical `$`-path form.
///
/// Conservative dot-form keys: non-empty ASCII identifier-style names. Every
/// other key — anything containing `.`, `[`, `]`, quotes, whitespace, control
/// characters, or non-ASCII — is emitted as a JSON-escaped bracket string
/// `["..."]` and round-trips exactly. Indices are emitted as `[n]`.
pub fn encode_path(segments: &[PathSegment]) -> String {
    let mut path = String::from("$");
    for segment in segments {
        match segment {
            PathSegment::Key(key) => {
                let plain = !key.is_empty()
                    && key
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
                if plain {
                    path.push('.');
                    path.push_str(key);
                } else {
                    path.push('[');
                    // `serde_json::to_string` on a `String` never fails.
                    path.push_str(&serde_json::to_string(key).unwrap_or_default());
                    path.push(']');
                }
            }
            PathSegment::Index(index) => {
                path.push('[');
                path.push_str(&index.to_string());
                path.push(']');
            }
        }
    }
    path
}

/// Parse a `$`-path produced by [`encode_path`]; `None` when malformed.
pub fn parse_path(path: &str) -> Option<Vec<PathSegment>> {
    let mut rest = path.strip_prefix('$')?;
    let mut segments = Vec::new();
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix('[') {
            if let Some(quoted) = after.strip_prefix('"') {
                // Find the closing unescaped quote, then decode the full JSON
                // string (handles `\"`, `\\`, `\uXXXX`, and control chars).
                let mut close = None;
                let mut escaped = false;
                for (offset, byte) in quoted.bytes().enumerate() {
                    if escaped {
                        escaped = false;
                    } else {
                        match byte {
                            b'\\' => escaped = true,
                            b'"' => {
                                close = Some(offset);
                                break;
                            }
                            _ => {}
                        }
                    }
                }
                let close = close?;
                // `after` still carries the opening quote at offset 0; the
                // closing one sits at `close + 1`.
                let key: String = serde_json::from_str(&after[..close + 2]).ok()?;
                rest = after[close + 2..].strip_prefix(']')?;
                segments.push(PathSegment::Key(key));
            } else {
                let end = after.find(']')?;
                let index: usize = after[..end].parse().ok()?;
                rest = &after[end + 1..];
                segments.push(PathSegment::Index(index));
            }
        } else {
            let after = rest.strip_prefix('.')?;
            let end = after.find(['.', '[']).unwrap_or(after.len());
            let key = &after[..end];
            if key.is_empty() {
                return None;
            }
            segments.push(PathSegment::Key(key.to_string()));
            rest = &after[end..];
        }
    }
    Some(segments)
}

/// Resolve a `$`-path inside a JSON value. Returns `None` for malformed paths
/// or missing keys/indices.
pub fn json_get<'a>(value: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
    let mut current = value;
    for segment in parse_path(path)? {
        current = match segment {
            PathSegment::Key(key) => current.get(key.as_str())?,
            PathSegment::Index(index) => current.get(index)?,
        };
    }
    Some(current)
}

#[cfg(test)]
mod tests {
    use super::{encode_path, json_get, parse_path, PathSegment};
    use serde_json::json;
    use serde_json::Map;

    fn key(key: &str) -> PathSegment {
        PathSegment::Key(key.to_string())
    }

    #[test]
    fn simple_keys_keep_the_plain_dot_form() {
        let segments = [key("a"), key("b"), PathSegment::Index(1)];
        assert_eq!(encode_path(&segments), "$.a.b[1]");
        assert_eq!(parse_path("$.a.b[1]"), Some(segments.to_vec()));
    }

    #[test]
    fn special_keys_round_trip_through_bracket_form() {
        for raw in ["a.b", "a[b", "a]b", "a\"b", "a\\b", "", "a\nb", "日本", "."] {
            let path = encode_path(&[key(raw)]);
            assert!(
                path.starts_with("$[\""),
                "key {raw:?} must use the bracket form, got {path}"
            );
            assert_eq!(
                parse_path(&path),
                Some(vec![key(raw)]),
                "round trip {raw:?}"
            );
        }
    }

    #[test]
    fn json_get_resolves_escaped_and_plain_keys() {
        let mut map = Map::new();
        map.insert("a.b".to_string(), json!("flat"));
        map.insert("a".to_string(), json!({ "b": "nested" }));
        map.insert("x[0]".to_string(), json!("bracketed"));
        let value = serde_json::Value::Object(map);

        assert_eq!(json_get(&value, "$[\"a.b\"]"), Some(&json!("flat")));
        assert_eq!(json_get(&value, "$.a.b"), Some(&json!("nested")));
        assert_eq!(json_get(&value, "$[\"x[0]\"]"), Some(&json!("bracketed")));
        assert_eq!(json_get(&value, "$"), Some(&value));
        assert_eq!(json_get(&value, "$.missing"), None);
        assert_eq!(json_get(&value, "a.b"), None, "paths must start with $");
        assert_eq!(
            json_get(&value, "$."),
            None,
            "empty dot segments are malformed"
        );
        assert_eq!(
            json_get(&value, "$[0]"),
            None,
            "index into an object misses"
        );
    }

    #[test]
    fn encoded_ambiguous_keys_never_collide_with_nested_ones() {
        let value = json!({ "a": { "b": "nested" }, "a.b": "flat" });
        // The bug this module fixes: "$.a.b" once resolved to "nested".
        assert_eq!(
            json_get(&value, &encode_path(&[key("a.b")])),
            Some(&json!("flat"))
        );
        assert_eq!(json_get(&value, "$.a.b"), Some(&json!("nested")));
    }
}
