// This contract code is also compiled by the service from its pinned public tree.
use serde_json::Value;
use std::collections::BTreeSet;

pub const MAX_BYTES: usize = 1 << 20;

const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;

pub fn valid_declaration(schema: &Value) -> bool {
    let Some(properties) = schema["properties"].as_object() else {
        return false;
    };
    if schema["type"] != "object"
        || schema["additionalProperties"] != false
        || !schema.as_object().is_some_and(|object| {
            object.keys().all(|key| {
                matches!(
                    key.as_str(),
                    "type" | "properties" | "additionalProperties" | "required"
                )
            })
        })
        || properties.len() > 256
    {
        return false;
    }
    if let Some(required) = schema.get("required") {
        let Some(required) = required.as_array() else {
            return false;
        };
        let mut names = BTreeSet::new();
        if !required.iter().all(|value| {
            value
                .as_str()
                .is_some_and(|key| properties.contains_key(key) && names.insert(key))
        }) {
            return false;
        }
    }
    properties
        .iter()
        .all(|(name, spec)| valid_name(name) && valid_spec(spec))
}

fn valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=64).contains(&bytes.len())
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'_')
}

fn valid_spec(spec: &Value) -> bool {
    let Some(kind) = spec["type"].as_str() else {
        return false;
    };
    let Some(fields) = spec.as_object() else {
        return false;
    };
    let bounds = match kind {
        "string" => Some(("minLength", "maxLength")),
        "number" | "integer" => Some(("minimum", "maximum")),
        "boolean" => None,
        _ => return false,
    };
    if !fields.iter().all(|(name, value)| match name.as_str() {
        "type" | "default" | "enum" => true,
        "title" => value
            .as_str()
            .is_some_and(|text| !text.is_empty() && text.chars().count() <= 120),
        "description" => value
            .as_str()
            .is_some_and(|text| text.chars().count() <= 4096),
        field if bounds.is_some_and(|(lo, hi)| field == lo || field == hi) => number(value)
            .is_some_and(|bound| match kind {
                "string" => bound >= 0.0 && bound.fract() == 0.0,
                "integer" => bound.fract() == 0.0,
                _ => true,
            }),
        _ => false,
    }) {
        return false;
    }
    if let Some((lo, hi)) = bounds
        && let (Some(lo), Some(hi)) = (number(&spec[lo]), number(&spec[hi]))
        && lo > hi
    {
        return false;
    }
    if let Some(values) = fields.get("enum") {
        let Some(values) = values.as_array().filter(|values| !values.is_empty()) else {
            return false;
        };
        let mut seen = BTreeSet::new();
        for value in values {
            if !matches_type_and_bounds(spec, value)
                || !scalar(value).is_some_and(|key| seen.insert(key))
            {
                return false;
            }
        }
    }
    fields
        .get("default")
        .is_none_or(|value| valid_value(spec, value))
}

fn number(value: &Value) -> Option<f64> {
    value.as_f64().filter(|value| {
        value.is_finite() && (value.fract() != 0.0 || value.abs() <= MAX_SAFE_INTEGER)
    })
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Scalar<'a> {
    Text(&'a str),
    Number(u64),
    Boolean(bool),
}

fn scalar(value: &Value) -> Option<Scalar<'_>> {
    match value {
        Value::String(value) => Some(Scalar::Text(value)),
        Value::Number(_) => number(value)
            .map(|value| Scalar::Number(if value == 0.0 { 0 } else { value.to_bits() })),
        Value::Bool(value) => Some(Scalar::Boolean(*value)),
        _ => None,
    }
}

fn in_bounds(value: f64, min: &Value, max: &Value) -> bool {
    number(min).is_none_or(|min| value >= min) && number(max).is_none_or(|max| value <= max)
}

fn matches_type_and_bounds(spec: &Value, value: &Value) -> bool {
    match spec["type"].as_str() {
        Some("boolean") => value.is_boolean(),
        Some("string") => value.as_str().is_some_and(|text| {
            in_bounds(
                text.chars().count() as f64,
                &spec["minLength"],
                &spec["maxLength"],
            )
        }),
        Some(kind @ ("number" | "integer")) => number(value).is_some_and(|value| {
            (kind == "number" || value.fract() == 0.0)
                && in_bounds(value, &spec["minimum"], &spec["maximum"])
        }),
        _ => false,
    }
}

fn valid_value(spec: &Value, value: &Value) -> bool {
    matches_type_and_bounds(spec, value)
        && spec["enum"]
            .as_array()
            .is_none_or(|allowed| allowed.iter().any(|member| scalar(member) == scalar(value)))
}

/// Apply defaults and validate values against an already checked declaration.
/// A nonempty error names the offending parameter without exposing its value.
pub(crate) fn validate_recovered(parameters: &Value) -> Result<(), crate::Error> {
    if !parameters.as_object().is_some_and(|object| {
        object.len() <= 256
            && object
                .iter()
                .all(|(name, value)| valid_name(name) && scalar(value).is_some())
    }) || crate::local::canonical(parameters)?.len() > MAX_BYTES
    {
        return Err(crate::Error::corruption());
    }
    Ok(())
}

pub fn effective(schema: &Value, supplied: &Value) -> Result<Value, String> {
    let mut values = supplied.as_object().cloned().ok_or_else(String::new)?;
    let properties = schema["properties"].as_object().ok_or_else(String::new)?;
    for (key, value) in &values {
        if !properties
            .get(key)
            .is_some_and(|spec| valid_value(spec, value))
        {
            return Err(key.clone());
        }
    }
    for (key, spec) in properties {
        if let Some(default) = spec.get("default") {
            values.entry(key.clone()).or_insert_with(|| default.clone());
        }
    }
    if let Some(required) = schema["required"].as_array() {
        for name in required {
            let key = name.as_str().ok_or_else(String::new)?;
            if !values.contains_key(key) {
                return Err(key.to_owned());
            }
        }
    }
    Ok(Value::Object(values))
}
