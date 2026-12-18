use axum::http::HeaderMap;
use serde_json::{Map, Value};

use super::{custom, source};
use crate::{model_http::FetchError, storage};

fn parse(value: &Value) -> Value {
    value
        .as_str()
        .and_then(|text| serde_yaml::from_str(text).ok())
        .unwrap_or_default()
}

fn mappings(value: &Value) -> impl Iterator<Item = &Map<String, Value>> {
    value
        .as_array()
        .map_or(std::slice::from_ref(value), Vec::as_slice)
        .iter()
        .filter_map(Value::as_object)
}

fn unsafe_key(key: &str) -> bool {
    matches!(key, "__proto__" | "constructor" | "prototype")
}

fn merge(target: &mut Map<String, Value>, additions: &Map<String, Value>) {
    for (key, value) in additions {
        if unsafe_key(key) {
            continue;
        }
        if let Some(nested) = value.as_object()
            && let Some(existing) = target.get_mut(key).and_then(Value::as_object_mut)
        {
            merge(existing, nested);
        } else {
            target.insert(key.clone(), value.clone());
        }
    }
}

fn remove(target: &mut Value, path: &str) {
    if path.is_empty() {
        return;
    }
    if let Some(map) = target.as_object_mut()
        && map.shift_remove(path).is_some()
    {
        return;
    }
    let mut current = target;
    let mut segments = path.split('.').peekable();
    while let Some(key) = segments.next() {
        if unsafe_key(key) {
            return;
        }
        let next = match current {
            Value::Object(map) if segments.peek().is_none() => {
                map.shift_remove(key);
                return;
            }
            Value::Object(map) => map.get_mut(key),
            Value::Array(array) => key
                .parse::<usize>()
                .ok()
                .and_then(|index| array.get_mut(index)),
            _ => None,
        };
        let Some(next) = next else { return };
        current = next;
    }
    // JavaScript serializes a deleted array element as null.
    *current = Value::Null;
}

pub(super) fn apply(
    body: &Value,
    payload: &mut Value,
    headers: &mut HeaderMap,
) -> Result<(), FetchError> {
    let custom = source(body) == "custom";
    let params = &body["additional_parameters"];
    let (include, exclude) = if custom {
        (&body["custom_include_body"], &body["custom_exclude_body"])
    } else {
        if !params.is_object() {
            return Ok(());
        }
        (&params["include_body"], &params["exclude_body"])
    };
    if let Some(target) = payload.as_object_mut() {
        for map in mappings(&parse(include)) {
            merge(target, map);
        }
        match parse(exclude) {
            Value::String(key) => remove(payload, &key),
            Value::Array(keys) => {
                for path in keys.iter().filter_map(Value::as_str) {
                    remove(payload, path);
                }
            }
            Value::Object(keys) => {
                for path in keys.keys() {
                    remove(payload, path);
                }
            }
            _ => {}
        }
    }
    if !custom {
        for map in mappings(&parse(&params["include_headers"])) {
            for (name, value) in map {
                if value.is_object()
                    || value.is_array()
                    || value.is_null()
                    || matches!(
                        name.to_ascii_lowercase().as_str(),
                        "authorization"
                            | "proxy-authorization"
                            | "x-api-key"
                            | "api-key"
                            | "x-goog-api-key"
                            | "cookie"
                            | "set-cookie"
                            | "host"
                            | "content-length"
                    )
                {
                    continue;
                }
                custom::insert_header(
                    headers,
                    name,
                    &storage::string_coercion(Some(value)),
                    false,
                )?;
            }
        }
    }
    Ok(())
}
