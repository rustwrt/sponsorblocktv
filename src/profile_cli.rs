// SPDX-License-Identifier: GPL-3.0-or-later
//! Closed command grammar for the shared-profile API. This module is deliberately
//! source-only: no process execution, socket calls, filesystem, or ad-hoc RPC.
use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{json, Map, Number, Value};
use std::fmt;

const MAX_POLICY_BYTES: usize = 4095;
const MAX_NAME_BYTES: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    Arguments,
    Identifier,
    Revision,
    Name,
    Policy,
    PolicySize,
}

impl ParseError {
    /// Stable, sanitized diagnostics: never includes the caller's input.
    pub fn message(self) -> &'static str {
        match self {
            Self::Arguments => "invalid profiles command or argument count",
            Self::Identifier => "invalid profile or TV identifier",
            Self::Revision => "invalid profile registry revision",
            Self::Name => "invalid profile name",
            Self::Policy => "invalid or duplicate-key profile policy JSON",
            Self::PolicySize => "profile policy exceeds size limit",
        }
    }

    pub fn code(self) -> &'static str {
        // Keep CLI grammar/validation errors in the existing exit-code-2
        // contract. A daemon-side POLICY_SIZE_LIMIT retains its own meaning.
        "INVALID_ARGUMENT"
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for ParseError {}

fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn id(s: &str) -> Result<&str, ParseError> {
    valid_id(s).then_some(s).ok_or(ParseError::Identifier)
}

fn revision(s: &str) -> Result<&str, ParseError> {
    // Exact bound before parsing; u64::MAX is 20 decimal digits.
    if s.len() < 34 || s.len() > 53 {
        return Err(ParseError::Revision);
    }
    let (epoch, seq) = s.split_once(':').ok_or(ParseError::Revision)?;
    let canonical_decimal = !seq.is_empty()
        && seq.bytes().all(|b| b.is_ascii_digit())
        && (seq == "0" || !seq.starts_with('0'))
        && seq.parse::<u64>().is_ok();
    if !valid_id(epoch) || !canonical_decimal {
        return Err(ParseError::Revision);
    }
    Ok(s)
}

fn name(s: &str) -> Result<&str, ParseError> {
    if s.is_empty()
        || s.len() > MAX_NAME_BYTES
        || s.trim_matches(|c: char| c.is_ascii_whitespace()) != s
        || s.chars().any(char::is_control)
        || s.to_lowercase() == "custom"
    {
        return Err(ParseError::Name);
    }
    Ok(s)
}

// serde_json::Value normally overwrites duplicate object keys. Reject them at
// every level, including escaped aliases, rather than passing ambiguous JSON to
// a downstream semantic validator. The normal serde_json recursive depth limit
// remains enabled; raw input is bounded before any deserialization.
struct StrictValue(Value);

impl<'de> Deserialize<'de> for StrictValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(StrictVisitor)
    }
}

struct StrictVisitor;

impl<'de> Visitor<'de> for StrictVisitor {
    type Value = StrictValue;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("unambiguous JSON value")
    }

    fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
        Ok(StrictValue(Value::Bool(v)))
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
        Ok(StrictValue(Value::Number(Number::from(v))))
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
        Ok(StrictValue(Value::Number(Number::from(v))))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
        Number::from_f64(v)
            .map(|n| StrictValue(Value::Number(n)))
            .ok_or_else(|| E::custom("invalid JSON number"))
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
        Ok(StrictValue(Value::String(v.into())))
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
        Ok(StrictValue(Value::String(v)))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(StrictValue(Value::Null))
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(StrictValue(Value::Null))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let mut values = Vec::new();
        while let Some(value) = seq.next_element::<StrictValue>()? {
            values.push(value.0);
        }
        Ok(StrictValue(Value::Array(values)))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
        let mut values = Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if values.contains_key(&key) {
                return Err(de::Error::custom("duplicate JSON key"));
            }
            values.insert(key, map.next_value::<StrictValue>()?.0);
        }
        Ok(StrictValue(Value::Object(values)))
    }
}

fn policy(s: &str) -> Result<Value, ParseError> {
    if s.len() > MAX_POLICY_BYTES {
        return Err(ParseError::PolicySize);
    }
    let StrictValue(value) = serde_json::from_str(s).map_err(|_| ParseError::Policy)?;
    if !value.is_object() {
        return Err(ParseError::Policy);
    }
    // Guard the actual normalized wire payload too, e.g. numeric formatting.
    if serde_json::to_vec(&value).map_err(|_| ParseError::Policy)?.len() > MAX_POLICY_BYTES {
        return Err(ParseError::PolicySize);
    }
    // Exact complete behavior-policy keys, types, values and category modes
    // belong to the authoritative daemon validator; this CLI validates shape.
    Ok(value)
}

/// Takes the complete command tail including its leading "profiles" token.
/// Only these six fixed methods are routable. Arguments are never interpolated
/// into a method name, key, shell command, file path or flags.
pub fn parse_profiles(args: &[&str]) -> Result<(&'static str, Value), ParseError> {
    Ok(match args {
        ["profiles", "list"] => ("profiles.list", json!({})),
        ["profiles", "get", i] => ("profiles.get", json!({"id": id(i)?})),
        ["profiles", "create", rev, n, p] => (
            "profiles.create",
            json!({"revision": revision(rev)?, "name": name(n)?, "policy": policy(p)?}),
        ),
        ["profiles", "update", rev, i, n, p] => (
            "profiles.update",
            json!({"revision": revision(rev)?, "id": id(i)?, "name": name(n)?, "policy": policy(p)?}),
        ),
        ["profiles", "delete", rev, i] => (
            "profiles.delete",
            json!({"revision": revision(rev)?, "id": id(i)?}),
        ),
        ["profiles", "assign", rev, tv, target] => {
            let selected = if *target == "custom" {
                Value::Null
            } else {
                json!(id(target)?)
            };
            (
                "profiles.assign",
                json!({"revision": revision(rev)?, "tv_id": id(tv)?, "profile_id": selected}),
            )
        }
        _ => return Err(ParseError::Arguments),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const TV: &str = "a0123456789abcdef001122334455667";
    const PROFILE: &str = "b0123456789abcdef001122334455667";
    const EPOCH: &str = "c0123456789abcdef001122334455667";
    const REV: &str = "c0123456789abcdef001122334455667:0";
    const POLICY: &str = r#"{"controller_mode":"cooperative"}"#;

    #[test]
    fn methods_and_only_expected_parameter_keys() {
        assert_eq!(parse_profiles(&["profiles","list"]).unwrap(), ("profiles.list",json!({})));
        assert_eq!(parse_profiles(&["profiles","get",PROFILE]).unwrap(),
            ("profiles.get",json!({"id":PROFILE})));
        assert_eq!(parse_profiles(&["profiles","create",REV,"Đêm",POLICY]).unwrap(),
            ("profiles.create",json!({"revision":REV,"name":"Đêm","policy":{"controller_mode":"cooperative"}})));
        assert_eq!(parse_profiles(&["profiles","update",REV,PROFILE,"Evening",POLICY]).unwrap(),
            ("profiles.update",json!({"revision":REV,"id":PROFILE,"name":"Evening","policy":{"controller_mode":"cooperative"}})));
        assert_eq!(parse_profiles(&["profiles","delete",REV,PROFILE]).unwrap(),
            ("profiles.delete",json!({"revision":REV,"id":PROFILE})));
        assert_eq!(parse_profiles(&["profiles","assign",REV,TV,PROFILE]).unwrap(),
            ("profiles.assign",json!({"revision":REV,"tv_id":TV,"profile_id":PROFILE})));
        assert_eq!(parse_profiles(&["profiles","assign",REV,TV,"custom"]).unwrap(),
            ("profiles.assign",json!({"revision":REV,"tv_id":TV,"profile_id":null})));
    }

    #[test]
    fn closed_grammar_no_extra_arguments_or_dynamic_methods() {
        let invalid: &[&[&str]] = &[
            &[], &["profiles"], &["profiles","list","extra"],
            &["profiles","read",PROFILE], &["profiles","rpc","profiles.delete"],
            &["profiles","get"], &["profiles","get",PROFILE,"--socket"],
            &["profiles","create",REV,"Name"],
            &["profiles","create",REV,"Name",POLICY,"extra"],
            &["profiles","update",REV,PROFILE,"Name"],
            &["profiles","delete",REV,PROFILE,"force"],
            &["profiles","assign",REV,TV], &["profiles","assign",REV,TV,PROFILE,"--json"],
            &["profiles.create",REV,"Name",POLICY],
        ];
        for argv in invalid {
            assert_eq!(parse_profiles(argv),Err(ParseError::Arguments),"{argv:?}");
        }
    }

    #[test]
    fn rejects_noncanonical_identifiers_at_every_position() {
        for bad in ["", "custom", "Custom", "a", "a0123456789ABCDEF001122334455667",
            "a0123456789abcdef00112233445566_", "a0123456789abcdef0011223344556677",
            " a0123456789abcdef001122334455667", "../path"] {
            assert_eq!(parse_profiles(&["profiles","get",bad]),Err(ParseError::Identifier));
            assert_eq!(parse_profiles(&["profiles","delete",REV,bad]),Err(ParseError::Identifier));
            assert_eq!(parse_profiles(&["profiles","update",REV,bad,"N",POLICY]),Err(ParseError::Identifier));
            assert_eq!(parse_profiles(&["profiles","assign",REV,bad,PROFILE]),Err(ParseError::Identifier));
            if bad != "custom" {
                assert_eq!(parse_profiles(&["profiles","assign",REV,TV,bad]),Err(ParseError::Identifier));
            }
        }
    }

    #[test]
    fn canonical_revision_string_and_full_u64_range() {
        for good in ["0","1","100","18446744073709551615"] {
            let value = format!("{EPOCH}:{good}");
            let (_, params) = parse_profiles(&["profiles","delete",&value,PROFILE]).unwrap();
            assert_eq!(params["revision"], value);
        }
        for bad in ["", "00", "01", "+1", "-1", "1.0", "1e2", " 1", "1 ",
            "18446744073709551616","184467440737095516150","1:2","０"] {
            let value = format!("{EPOCH}:{bad}");
            assert_eq!(parse_profiles(&["profiles","create",&value,"N",POLICY]),Err(ParseError::Revision));
            assert_eq!(parse_profiles(&["profiles","update",&value,PROFILE,"N",POLICY]),Err(ParseError::Revision));
            assert_eq!(parse_profiles(&["profiles","delete",&value,PROFILE]),Err(ParseError::Revision));
            assert_eq!(parse_profiles(&["profiles","assign",&value,TV,PROFILE]),Err(ParseError::Revision));
        }
        for bad in ["0","epoch:1","C0123456789abcdef001122334455667:1","c0123456789abcdef00112233445566_:1"] {
            assert_eq!(parse_profiles(&["profiles","delete",bad,PROFILE]),Err(ParseError::Revision));
        }
    }

    #[test]
    fn names_preserve_utf8_enforce_bytes_controls_and_reserved_custom() {
        let good = "😀".repeat(16);
        assert_eq!(good.len(),64);
        assert!(parse_profiles(&["profiles","create",REV,&good,POLICY]).is_ok());
        for bad in ["", " ", " foo", "foo ", "foo\t", "foo\nbar", "a\0b",
            "x\u{007f}y", "x\u{0085}y", "Custom", "CUSTOM", "custom"] {
            assert_eq!(parse_profiles(&["profiles","create",REV,bad,POLICY]),Err(ParseError::Name));
            assert_eq!(parse_profiles(&["profiles","update",REV,PROFILE,bad,POLICY]),Err(ParseError::Name));
        }
        let oversized = "😀".repeat(17);
        assert_eq!(parse_profiles(&["profiles","create",REV,&oversized,POLICY]),Err(ParseError::Name));
        // Shell metacharacters in a legitimate name are data, never executable.
        let (_, params) = parse_profiles(&["profiles","create",REV,"Room; $() & |",POLICY]).unwrap();
        assert_eq!(params["name"], "Room; $() & |");
    }

    #[test]
    fn policy_bounds_object_shape_and_duplicate_keys() {
        for malformed in ["", "{", "null","true","1","[]",r#""text""#,
            r#"{"x":"a","x":"b"}"#,
            r#"{"x":"a","\u0078":"b"}"#,
            r#"{"outer":{"x":1,"x":2}}"#,
            r#"{"outer":[{"x":1,"x":2}]}"#,
            r#"{} {}"#,r#"{"x":NaN}"#,r#"{"x":1,}"#] {
            assert_eq!(parse_profiles(&["profiles","create",REV,"N",malformed]),Err(ParseError::Policy));
        }
        let exact = format!(r#"{{"x":"{}"}}"#,"z".repeat(MAX_POLICY_BYTES - 8));
        assert_eq!(exact.len(),MAX_POLICY_BYTES);
        assert!(parse_profiles(&["profiles","create",REV,"N",&exact]).is_ok());
        let larger = format!(" {exact}");
        assert_eq!(larger.len(),MAX_POLICY_BYTES + 1);
        assert_eq!(parse_profiles(&["profiles","create",REV,"N",&larger]),Err(ParseError::PolicySize));
        let nested = format!("{{\"x\":{}0{}}}", "[".repeat(200),"]".repeat(200));
        assert_eq!(parse_profiles(&["profiles","create",REV,"N",&nested]),Err(ParseError::Policy));
    }
}
