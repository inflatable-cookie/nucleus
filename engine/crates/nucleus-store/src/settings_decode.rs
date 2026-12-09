//! Path-tracking, secret-safe JSON decoding for settings domains and write requests.

use std::fmt::{self, Write as _};

use serde::de::{
    self, DeserializeOwned, DeserializeSeed, Deserializer, EnumAccess, MapAccess, SeqAccess,
    VariantAccess, Visitor,
};
use serde_json::Value;

use crate::StorageError;

#[derive(Debug, Clone)]
enum PathSegment {
    Field(String),
    Index(usize),
}

/// Deserialize a settings payload while naming the failing JSON field and reason
/// without echoing submitted scalar values that might hold secrets.
///
/// # Errors
/// Returns [`StorageError::InvalidSettings`] with the failing field path and reason.
pub fn decode_settings<T: DeserializeOwned>(value: Value) -> Result<T, StorageError> {
    decode_domain(value).map_err(StorageError::InvalidSettings)
}

pub(crate) fn decode_domain<T: DeserializeOwned>(value: Value) -> Result<T, String> {
    let mut path = Vec::new();
    T::deserialize(PathDeserializer {
        inner: value,
        path: &mut path,
    })
    .map_err(|error| format_decode_error(&path, &error.to_string()))
}

fn format_path(segments: &[PathSegment], leaf: Option<&str>) -> String {
    let mut out = String::new();
    for segment in segments {
        match segment {
            PathSegment::Field(name) => push_field(&mut out, name),
            PathSegment::Index(index) => {
                let _ = write!(out, "[{index}]");
            }
        }
    }
    if let Some(name) = leaf {
        push_field(&mut out, name);
    }
    out
}

fn push_field(out: &mut String, name: &str) {
    let simple = !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
    if simple {
        if !out.is_empty() {
            out.push('.');
        }
        out.push_str(name);
    } else {
        let _ = write!(out, "[{name:?}]");
    }
}

fn format_decode_error(path: &[PathSegment], raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix("unknown field `")
        && let Some((field, tail)) = rest.split_once('`')
    {
        let full = format_path(path, Some(field));
        let expected = tail.strip_prefix(", ").unwrap_or("").trim();
        return if expected.is_empty() {
            format!("{full}: unknown field")
        } else {
            format!("{full}: unknown field ({expected})")
        };
    }
    if let Some(rest) = raw.strip_prefix("missing field `")
        && let Some((field, _)) = rest.split_once('`')
    {
        return format!("{}: missing required field", format_path(path, Some(field)));
    }
    if let Some(rest) = raw.strip_prefix("duplicate field `")
        && let Some((field, _)) = rest.split_once('`')
    {
        return format!("{}: duplicate field", format_path(path, Some(field)));
    }

    let prefix = if path.is_empty() {
        "request".to_owned()
    } else {
        format_path(path, None)
    };
    if let Some(rest) = raw.strip_prefix("unknown variant `")
        && let Some((_, tail)) = rest.split_once("`, ")
    {
        return format!("{prefix}: unknown variant ({})", tail.trim());
    }
    for (tag, label) in [
        ("invalid type: ", "invalid type"),
        ("invalid value: ", "invalid value"),
    ] {
        if let Some(rest) = raw.strip_prefix(tag)
            && let Some((got, expected)) = split_expected(rest)
        {
            return format!(
                "{prefix}: {label} ({expected}, got {})",
                sanitize_unexpected(got)
            );
        }
    }
    if let Some(rest) = raw.strip_prefix("invalid length ")
        && let Some((len, expected)) = rest.split_once(", ")
    {
        return format!("{prefix}: invalid length {len} ({})", expected.trim());
    }
    format!("{prefix}: {}", strip_quoted_literals(raw))
}

fn split_expected(rest: &str) -> Option<(&str, &str)> {
    // Walk outside double quotes and backticks so ", expected " inside a string literal
    // does not split prematurely.
    let bytes = rest.as_bytes();
    let mut in_quotes = false;
    let mut in_backticks = false;
    let mut escaped = false;
    let needle = b", expected ";
    for (idx, &byte) in bytes.iter().enumerate() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_quotes {
            match byte {
                b'\\' => escaped = true,
                b'"' => in_quotes = false,
                _ => {}
            }
            continue;
        }
        if in_backticks {
            if byte == b'`' {
                in_backticks = false;
            }
            continue;
        }
        match byte {
            b'"' => in_quotes = true,
            b'`' => in_backticks = true,
            _ if bytes[idx..].starts_with(needle) => {
                let got = &rest[..idx];
                let expected = &rest[idx + 2..];
                return Some((got, expected.trim()));
            }
            _ => {}
        }
    }
    None
}

fn sanitize_unexpected(got: &str) -> &'static str {
    if got.starts_with("null") {
        "null"
    } else if got.starts_with("boolean") {
        "boolean"
    } else if got.starts_with("integer") {
        "integer"
    } else if got.starts_with("floating point") {
        "number"
    } else if got.starts_with("string") {
        "string"
    } else if got.starts_with("byte array") {
        "bytes"
    } else if got.starts_with("sequence") {
        "array"
    } else if got.starts_with("map") {
        "object"
    } else if got.starts_with("unit") {
        "unit"
    } else {
        "unexpected value"
    }
}

fn strip_quoted_literals(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '"' {
            let mut escaped = false;
            for inner in chars.by_ref() {
                if escaped {
                    escaped = false;
                } else if inner == '\\' {
                    escaped = true;
                } else if inner == '"' {
                    break;
                }
            }
            out.push_str("<redacted>");
        } else {
            out.push(ch);
        }
    }
    out
}

struct PathDeserializer<'a, D> {
    inner: D,
    path: &'a mut Vec<PathSegment>,
}

macro_rules! forward_deserialize {
    ($($method:ident),* $(,)?) => {
        $(
            fn $method<V>(self, visitor: V) -> Result<V::Value, Self::Error>
            where
                V: Visitor<'de>,
            {
                self.inner.$method(PathVisitor {
                    inner: visitor,
                    path: self.path,
                })
            }
        )*
    };
}

impl<'de, D> Deserializer<'de> for PathDeserializer<'_, D>
where
    D: Deserializer<'de>,
{
    type Error = D::Error;

    forward_deserialize!(
        deserialize_any,
        deserialize_bool,
        deserialize_i8,
        deserialize_i16,
        deserialize_i32,
        deserialize_i64,
        deserialize_u8,
        deserialize_u16,
        deserialize_u32,
        deserialize_u64,
        deserialize_f32,
        deserialize_f64,
        deserialize_char,
        deserialize_str,
        deserialize_string,
        deserialize_bytes,
        deserialize_byte_buf,
        deserialize_unit,
        deserialize_seq,
        deserialize_map,
        deserialize_identifier,
        deserialize_ignored_any,
    );

    fn deserialize_option<V>(self, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_option(PathVisitor {
            inner: visitor,
            path: self.path,
        })
    }

    fn deserialize_unit_struct<V>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_unit_struct(
            name,
            PathVisitor {
                inner: visitor,
                path: self.path,
            },
        )
    }

    fn deserialize_newtype_struct<V>(
        self,
        name: &'static str,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_newtype_struct(
            name,
            PathVisitor {
                inner: visitor,
                path: self.path,
            },
        )
    }

    fn deserialize_tuple<V>(self, len: usize, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_tuple(
            len,
            PathVisitor {
                inner: visitor,
                path: self.path,
            },
        )
    }

    fn deserialize_tuple_struct<V>(
        self,
        name: &'static str,
        len: usize,
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_tuple_struct(
            name,
            len,
            PathVisitor {
                inner: visitor,
                path: self.path,
            },
        )
    }

    fn deserialize_struct<V>(
        self,
        name: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_struct(
            name,
            fields,
            PathVisitor {
                inner: visitor,
                path: self.path,
            },
        )
    }

    fn deserialize_enum<V>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.deserialize_enum(
            name,
            variants,
            PathVisitor {
                inner: visitor,
                path: self.path,
            },
        )
    }
}

struct PathVisitor<'a, V> {
    inner: V,
    path: &'a mut Vec<PathSegment>,
}

impl<'de, V> Visitor<'de> for PathVisitor<'_, V>
where
    V: Visitor<'de>,
{
    type Value = V::Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.expecting(formatter)
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<Self::Value, E> {
        self.inner.visit_bool(value)
    }

    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
        self.inner.visit_i64(value)
    }

    fn visit_i128<E: de::Error>(self, value: i128) -> Result<Self::Value, E> {
        self.inner.visit_i128(value)
    }

    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
        self.inner.visit_u64(value)
    }

    fn visit_u128<E: de::Error>(self, value: u128) -> Result<Self::Value, E> {
        self.inner.visit_u128(value)
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
        self.inner.visit_f64(value)
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        self.inner.visit_str(value)
    }

    fn visit_borrowed_str<E: de::Error>(self, value: &'de str) -> Result<Self::Value, E> {
        self.inner.visit_borrowed_str(value)
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
        self.inner.visit_string(value)
    }

    fn visit_bytes<E: de::Error>(self, value: &[u8]) -> Result<Self::Value, E> {
        self.inner.visit_bytes(value)
    }

    fn visit_byte_buf<E: de::Error>(self, value: Vec<u8>) -> Result<Self::Value, E> {
        self.inner.visit_byte_buf(value)
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        self.inner.visit_none()
    }

    fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        self.inner.visit_some(PathDeserializer {
            inner: deserializer,
            path: self.path,
        })
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        self.inner.visit_unit()
    }

    fn visit_newtype_struct<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        self.inner.visit_newtype_struct(PathDeserializer {
            inner: deserializer,
            path: self.path,
        })
    }

    fn visit_seq<A>(self, seq: A) -> Result<Self::Value, A::Error>
    where
        A: SeqAccess<'de>,
    {
        self.inner.visit_seq(PathSeqAccess {
            inner: seq,
            path: self.path,
            index: 0,
        })
    }

    fn visit_map<A>(self, map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        self.inner.visit_map(PathMapAccess {
            inner: map,
            path: self.path,
            current_key: None,
        })
    }

    fn visit_enum<A>(self, data: A) -> Result<Self::Value, A::Error>
    where
        A: EnumAccess<'de>,
    {
        self.inner.visit_enum(PathEnumAccess {
            inner: data,
            path: self.path,
        })
    }
}

struct PathSeed<'a, S> {
    inner: S,
    path: &'a mut Vec<PathSegment>,
}

impl<'de, S> DeserializeSeed<'de> for PathSeed<'_, S>
where
    S: DeserializeSeed<'de>,
{
    type Value = S::Value;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        self.inner.deserialize(PathDeserializer {
            inner: deserializer,
            path: self.path,
        })
    }
}

struct PathSeqAccess<'a, A> {
    inner: A,
    path: &'a mut Vec<PathSegment>,
    index: usize,
}

impl<'de, A> SeqAccess<'de> for PathSeqAccess<'_, A>
where
    A: SeqAccess<'de>,
{
    type Error = A::Error;

    fn next_element_seed<T>(&mut self, seed: T) -> Result<Option<T::Value>, Self::Error>
    where
        T: DeserializeSeed<'de>,
    {
        let index = self.index;
        self.index += 1;
        self.path.push(PathSegment::Index(index));
        let value = self.inner.next_element_seed(PathSeed {
            inner: seed,
            path: self.path,
        })?;
        self.path.pop();
        Ok(value)
    }

    fn size_hint(&self) -> Option<usize> {
        self.inner.size_hint()
    }
}

struct PathMapAccess<'a, A> {
    inner: A,
    path: &'a mut Vec<PathSegment>,
    current_key: Option<String>,
}

impl<'de, A> MapAccess<'de> for PathMapAccess<'_, A>
where
    A: MapAccess<'de>,
{
    type Error = A::Error;

    fn next_key_seed<K>(&mut self, seed: K) -> Result<Option<K::Value>, Self::Error>
    where
        K: DeserializeSeed<'de>,
    {
        self.current_key = None;
        self.inner.next_key_seed(KeyCaptureSeed {
            inner: seed,
            captured: &mut self.current_key,
        })
    }

    fn next_value_seed<V>(&mut self, seed: V) -> Result<V::Value, Self::Error>
    where
        V: DeserializeSeed<'de>,
    {
        let pushed = if let Some(key) = self.current_key.take() {
            self.path.push(PathSegment::Field(key));
            true
        } else {
            false
        };
        let value = self.inner.next_value_seed(PathSeed {
            inner: seed,
            path: self.path,
        })?;
        if pushed {
            self.path.pop();
        }
        Ok(value)
    }

    fn size_hint(&self) -> Option<usize> {
        self.inner.size_hint()
    }
}

struct PathEnumAccess<'a, A> {
    inner: A,
    path: &'a mut Vec<PathSegment>,
}

impl<'a, 'de, A> EnumAccess<'de> for PathEnumAccess<'a, A>
where
    A: EnumAccess<'de>,
{
    type Error = A::Error;
    type Variant = PathVariantAccess<'a, A::Variant>;

    fn variant_seed<V>(self, seed: V) -> Result<(V::Value, Self::Variant), Self::Error>
    where
        V: DeserializeSeed<'de>,
    {
        let (variant, access) = self.inner.variant_seed(seed)?;
        Ok((
            variant,
            PathVariantAccess {
                inner: access,
                path: self.path,
            },
        ))
    }
}

struct PathVariantAccess<'a, A> {
    inner: A,
    path: &'a mut Vec<PathSegment>,
}

impl<'de, A> VariantAccess<'de> for PathVariantAccess<'_, A>
where
    A: VariantAccess<'de>,
{
    type Error = A::Error;

    fn unit_variant(self) -> Result<(), Self::Error> {
        self.inner.unit_variant()
    }

    fn newtype_variant_seed<T>(self, seed: T) -> Result<T::Value, Self::Error>
    where
        T: DeserializeSeed<'de>,
    {
        self.inner.newtype_variant_seed(PathSeed {
            inner: seed,
            path: self.path,
        })
    }

    fn tuple_variant<V>(self, len: usize, visitor: V) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.tuple_variant(
            len,
            PathVisitor {
                inner: visitor,
                path: self.path,
            },
        )
    }

    fn struct_variant<V>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Self::Error>
    where
        V: Visitor<'de>,
    {
        self.inner.struct_variant(
            fields,
            PathVisitor {
                inner: visitor,
                path: self.path,
            },
        )
    }
}

struct KeyCaptureSeed<'a, S> {
    inner: S,
    captured: &'a mut Option<String>,
}

impl<'de, S> DeserializeSeed<'de> for KeyCaptureSeed<'_, S>
where
    S: DeserializeSeed<'de>,
{
    type Value = S::Value;

    fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
    where
        D: Deserializer<'de>,
    {
        self.inner.deserialize(KeyCaptureDeserializer {
            inner: deserializer,
            captured: self.captured,
        })
    }
}

struct KeyCaptureDeserializer<'a, D> {
    inner: D,
    captured: &'a mut Option<String>,
}

macro_rules! forward_key_deserialize {
    ($($method:ident),* $(,)?) => {
        $(
            fn $method<V>(self, visitor: V) -> Result<V::Value, Self::Error>
            where
                V: Visitor<'de>,
            {
                self.inner.$method(KeyCaptureVisitor {
                    inner: visitor,
                    captured: self.captured,
                })
            }
        )*
    };
}

impl<'de, D> Deserializer<'de> for KeyCaptureDeserializer<'_, D>
where
    D: Deserializer<'de>,
{
    type Error = D::Error;

    forward_key_deserialize!(
        deserialize_any,
        deserialize_str,
        deserialize_string,
        deserialize_identifier,
        deserialize_ignored_any,
    );

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 char bytes byte_buf option unit
        unit_struct newtype_struct seq tuple tuple_struct map struct enum
    }
}

struct KeyCaptureVisitor<'a, V> {
    inner: V,
    captured: &'a mut Option<String>,
}

impl<'de, V> Visitor<'de> for KeyCaptureVisitor<'_, V>
where
    V: Visitor<'de>,
{
    type Value = V::Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.expecting(formatter)
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
        *self.captured = Some(value.to_owned());
        self.inner.visit_str(value)
    }

    fn visit_borrowed_str<E: de::Error>(self, value: &'de str) -> Result<Self::Value, E> {
        *self.captured = Some(value.to_owned());
        self.inner.visit_borrowed_str(value)
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
        *self.captured = Some(value.clone());
        self.inner.visit_string(value)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{DispatchSettings, EngineSettings, Hosts, Profiles};

    #[test]
    fn decode_settings_names_field_path_and_reason_without_leaking_secrets() {
        let err = decode_settings::<Hosts>(json!({
            "t3": "http://user:probe-secret-value@127.0.0.1:4500/"
        }))
        .unwrap_err()
        .to_string();
        assert!(err.starts_with("t3: "), "{err}");
        assert!(err.contains("invalid type"), "{err}");
        assert!(!err.contains("probe-secret-value"), "{err}");

        let err = decode_settings::<Hosts>(json!({
            "t3": {"endpoint": "http://127.0.0.1:4500/", "bearer": "extra-secret"}
        }))
        .unwrap_err()
        .to_string();
        assert!(err.starts_with("t3.bearer: "), "{err}");
        assert!(err.contains("unknown field"), "{err}");
        assert!(!err.contains("extra-secret"), "{err}");

        let err = decode_settings::<Hosts>(json!({
            "t3": {"endpoint": "http://127.0.0.1:4500/"}
        }))
        .unwrap_err()
        .to_string();
        assert_eq!(err, "t3.credentialRef: missing required field");

        let err = decode_settings::<Hosts>(json!({
            "t3": {"endpoint": "not-a-url-secret", "credentialRef": "T3_KEY"}
        }))
        .unwrap_err()
        .to_string();
        assert!(err.starts_with("t3.endpoint: "), "{err}");
        assert!(!err.contains("not-a-url-secret"), "{err}");

        let err = decode_settings::<EngineSettings>(json!({
            "placement": "secret-placement"
        }))
        .unwrap_err()
        .to_string();
        assert!(err.starts_with("placement: unknown variant"), "{err}");
        assert!(!err.contains("secret-placement"), "{err}");

        let err = decode_settings::<Profiles>(json!({
            "profiles": [{
                "name": "P",
                "selection": {"id": "p", "provider": "codex", "model": 42}
            }]
        }))
        .unwrap_err()
        .to_string();
        assert!(err.starts_with("profiles[0].selection.model: "), "{err}");
        assert!(err.contains("invalid type"), "{err}");

        let err = decode_settings::<DispatchSettings>(json!({
            "usage": "normal",
            "usageUntilMs": null,
            "heavySlots": 1,
            "totalSlots": "many"
        }))
        .unwrap_err()
        .to_string();
        assert!(err.starts_with("totalSlots: "), "{err}");
        assert!(err.contains("invalid type"), "{err}");
    }
}
