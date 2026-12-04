use serde_json::Value;

pub(crate) fn str_field(v: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|k| v.get(*k).and_then(Value::as_str))
        .map(ToString::to_string)
}

pub(crate) fn u64_field(v: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|k| v.get(*k).and_then(Value::as_u64))
}

pub(crate) fn i32_field(v: &Value, keys: &[&str]) -> Option<i32> {
    keys.iter()
        .find_map(|k| v.get(*k).and_then(Value::as_i64))
        .map(|n| n as i32)
}

pub(crate) fn f64_field(v: &Value, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|k| v.get(*k).and_then(Value::as_f64))
}

pub(crate) fn bool_field(v: &Value, keys: &[&str]) -> Option<bool> {
    keys.iter().find_map(|k| v.get(*k).and_then(Value::as_bool))
}

pub(crate) fn array_field<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a Vec<Value>> {
    v.as_array()
        .or_else(|| keys.iter().find_map(|k| v.get(*k).and_then(Value::as_array)))
}

pub(crate) fn parse_lines_json(lines: &[String]) -> Option<Value> {
    if let Some(first) = lines.first()
        && let Ok(val) = serde_json::from_str::<Value>(first)
    {
        return Some(val);
    }
    serde_json::from_str::<Value>(&lines.join("\n")).ok()
}
