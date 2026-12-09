use serde_json::{Map, Value};

use crate::process::{
    AgentError, LABEL_MAX_CHARS, MAX_WAIT_SECONDS, TEXT_MAX_BYTES,
};

pub const HOST_OPS: &[&str] = &[
    "pi_watch",
    "pi_view",
    "pi_claim",
    "pi_observe",
    "pi_release",
    "pi_uncertain",
    "pi_detach",
];

pub const DIAGNOSTICS: &[&str] = &["ping", "doctor"];

pub const DELIVERY_OPS: &[&str] = &["wait", "result", "inspect", "soft_interrupt"];

#[derive(Clone, Copy)]
enum StrPattern {
    Any,
    NonWhitespace,
    Identifier,
    Hex64,
}

#[derive(Clone, Copy)]
enum PropSchema {
    Str {
        min_len: usize,
        max_len: usize,
        pattern: StrPattern,
        max_bytes: Option<usize>,
        enum_vals: Option<&'static [&'static str]>,
    },
    Int {
        min: i64,
        max: i64,
    },
    Bool,
    StrOrBool,
    ArrayOf {
        item: &'static PropSchema,
        max_items: usize,
    },
}

impl PropSchema {
    const fn str_any(min_len: usize, max_len: usize) -> Self {
        Self::Str {
            min_len,
            max_len,
            pattern: StrPattern::Any,
            max_bytes: None,
            enum_vals: None,
        }
    }

    const fn str_enum(vals: &'static [&'static str]) -> Self {
        Self::Str {
            min_len: 0,
            max_len: 65_536,
            pattern: StrPattern::Any,
            max_bytes: None,
            enum_vals: Some(vals),
        }
    }
}

struct ObjectSchema {
    properties: &'static [(&'static str, PropSchema)],
    required: &'static [&'static str],
    allow_scope: bool,
}

const S_SCHEMA: PropSchema = PropSchema::str_any(0, 65_536);
const LABEL_SCHEMA: PropSchema = PropSchema::Str {
    min_len: 1,
    max_len: LABEL_MAX_CHARS,
    pattern: StrPattern::NonWhitespace,
    max_bytes: None,
    enum_vals: None,
};
const ID_SCHEMA: PropSchema = PropSchema::Str {
    min_len: 1,
    max_len: LABEL_MAX_CHARS,
    pattern: StrPattern::Identifier,
    max_bytes: None,
    enum_vals: None,
};
const TEXT_SCHEMA: PropSchema = PropSchema::Str {
    min_len: 1,
    max_len: TEXT_MAX_BYTES,
    pattern: StrPattern::NonWhitespace,
    max_bytes: Some(TEXT_MAX_BYTES),
    enum_vals: None,
};
const ACCESS_SCHEMA: PropSchema = PropSchema::str_enum(&["read", "write"]);
const WAIT_MODE_SCHEMA: PropSchema = PropSchema::str_enum(&["any", "all"]);
const SORT_SCHEMA: PropSchema = PropSchema::str_enum(&["updated", "created"]);
const DETAIL_SCHEMA: PropSchema = PropSchema::str_enum(&["tools", "full"]);
const SEND_MODE_SCHEMA: PropSchema = PropSchema::str_enum(&["send", "steer", "follow_up"]);
const EVENT_HASH_SCHEMA: PropSchema = PropSchema::str_any(64, 64);
const HEX64_SCHEMA: PropSchema = PropSchema::Str {
    min_len: 0,
    max_len: 65_536,
    pattern: StrPattern::Hex64,
    max_bytes: None,
    enum_vals: None,
};

const MAX_SAFE_INT: i64 = (1_i64 << 53) - 1;
const MAX_I32: i64 = (1_i64 << 31) - 1;

fn invalid(msg: impl Into<String>) -> AgentError {
    AgentError::new("invalid_argument", msg)
}

fn is_identifier(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn validate_prop(value: &Value, schema: &PropSchema, path: &str) -> Result<(), AgentError> {
    match schema {
        PropSchema::Str {
            min_len,
            max_len,
            pattern,
            max_bytes,
            enum_vals,
        } => {
            let s = value.as_str().ok_or_else(|| invalid(format!("{path} must be string")))?;
            if let Some(allowed) = enum_vals
                && !allowed.contains(&s)
            {
                return Err(invalid(format!("{path} is not an allowed value")));
            }
            let char_len = s.chars().count();
            if char_len < *min_len || char_len > *max_len || s.contains('\0') {
                return Err(invalid(format!("{path} has invalid length or contains NUL")));
            }
            let pat_ok = match pattern {
                StrPattern::Any => true,
                StrPattern::NonWhitespace => s.chars().any(|c| !c.is_whitespace()),
                StrPattern::Identifier => is_identifier(s),
                StrPattern::Hex64 => is_hex64(s),
            };
            if !pat_ok {
                return Err(invalid(format!("{path} has invalid characters")));
            }
            if let Some(limit) = max_bytes {
                if s.trim().is_empty() || s.contains('\0') {
                    return Err(invalid(format!("{path} must be nonempty text without NUL")));
                }
                if s.len() > *limit {
                    return Err(invalid(format!("{path} exceeds {limit} UTF-8 bytes")));
                }
            }
            Ok(())
        }
        PropSchema::Int { min, max } => {
            let n = value.as_i64().ok_or_else(|| invalid(format!("{path} must be integer")))?;
            if n < *min || n > *max {
                return Err(invalid(format!("{path} out of range")));
            }
            Ok(())
        }
        PropSchema::Bool => {
            if !value.is_boolean() {
                return Err(invalid(format!("{path} must be boolean")));
            }
            Ok(())
        }
        PropSchema::StrOrBool => {
            if value.is_boolean() {
                return Ok(());
            }
            if let Some(s) = value.as_str()
                && s.chars().count() <= 65_536
                && !s.contains('\0')
            {
                return Ok(());
            }
            Err(invalid(format!("{path} has an unsupported type")))
        }
        PropSchema::ArrayOf { item, max_items } => {
            let arr = value.as_array().ok_or_else(|| invalid(format!("{path} must be array")))?;
            if arr.len() > *max_items {
                return Err(invalid(format!("{path} has too many items")));
            }
            let item_path = format!("{path}[]");
            for elem in arr {
                validate_prop(elem, item, &item_path)?;
            }
            Ok(())
        }
    }
}

fn lookup_prop<'a>(schema: &'a ObjectSchema, key: &str) -> Option<&'a PropSchema> {
    if schema.allow_scope && key == "scope" {
        return Some(&ID_SCHEMA);
    }
    schema.properties.iter().find(|(pk, _)| *pk == key).map(|(_, s)| s)
}

fn validate_object(obj: &Map<String, Value>, schema: &ObjectSchema, path: &str) -> Result<(), AgentError> {
    let mut missing: Vec<&str> = schema
        .required
        .iter()
        .copied()
        .filter(|k| !obj.contains_key(*k))
        .collect();
    if !missing.is_empty() {
        missing.sort();
        return Err(invalid(format!("Missing {path}: {missing:?}")));
    }
    let mut unknown: Vec<&str> = obj
        .keys()
        .map(String::as_str)
        .filter(|k| lookup_prop(schema, k).is_none())
        .collect();
    if !unknown.is_empty() {
        unknown.sort();
        return Err(invalid(format!("Unknown {path}: {unknown:?}")));
    }
    for (k, v) in obj {
        if let Some(prop_schema) = lookup_prop(schema, k) {
            validate_prop(v, prop_schema, &format!("{path}.{k}"))?;
        }
    }
    Ok(())
}

// --- Shared op property definitions (native tools omit `scope` and drop `request_id`/`ui_request_id` from required) ---

const SPAWN_PROPS: &[(&str, PropSchema)] = &[
    ("request_id", ID_SCHEMA),
    ("cwd", S_SCHEMA),
    ("task", TEXT_SCHEMA),
    ("name", LABEL_SCHEMA),
    ("profile", S_SCHEMA),
    ("model", S_SCHEMA),
    ("thinking", LABEL_SCHEMA),
    ("access", ACCESS_SCHEMA),
    ("idle_timeout_seconds", PropSchema::Int { min: 1, max: 604_800 }),
];
const WAIT_PROPS: &[(&str, PropSchema)] = &[
    ("run_ids", PropSchema::ArrayOf { item: &ID_SCHEMA, max_items: 100 }),
    ("agent_ids", PropSchema::ArrayOf { item: &LABEL_SCHEMA, max_items: 100 }),
    ("mode", WAIT_MODE_SCHEMA),
    ("timeout_seconds", PropSchema::Int { min: 0, max: MAX_WAIT_SECONDS as i64 }),
];
const LIST_PROPS: &[(&str, PropSchema)] = &[
    ("limit", PropSchema::Int { min: 1, max: 50 }),
    ("query", PropSchema::str_any(0, LABEL_MAX_CHARS)),
    ("sort", SORT_SCHEMA),
    ("offset", PropSchema::Int { min: 0, max: MAX_I32 }),
];
const INSPECT_PROPS: &[(&str, PropSchema)] = &[
    ("agent_id", LABEL_SCHEMA),
    ("after", PropSchema::Int { min: 0, max: i64::MAX }),
    ("limit", PropSchema::Int { min: 1, max: 100 }),
    ("max_bytes", PropSchema::Int { min: 1024, max: 16_384 }),
    ("detail", DETAIL_SCHEMA),
];
const RESULT_PROPS: &[(&str, PropSchema)] = &[
    ("run_id", ID_SCHEMA),
    ("agent_id", LABEL_SCHEMA),
    ("offset", PropSchema::Int { min: 0, max: i64::MAX }),
    ("max_bytes", PropSchema::Int { min: 256, max: 16_384 }),
];
const ANSWER_PROPS: &[(&str, PropSchema)] = &[
    ("agent_id", LABEL_SCHEMA),
    ("request_id", ID_SCHEMA),
    ("ui_request_id", S_SCHEMA),
    ("answer", PropSchema::StrOrBool),
];
const MESSAGE_PROPS: &[(&str, PropSchema)] = &[
    ("agent_id", LABEL_SCHEMA),
    ("request_id", ID_SCHEMA),
    ("message", TEXT_SCHEMA),
];
const INTERRUPT_PROPS: &[(&str, PropSchema)] = &[
    ("agent_id", LABEL_SCHEMA),
    ("request_id", ID_SCHEMA),
];
const SHUTDOWN_PROPS: &[(&str, PropSchema)] = &[
    ("force", PropSchema::Bool),
    ("if_idle", PropSchema::Bool),
    ("expected_pid", PropSchema::Int { min: 1, max: MAX_SAFE_INT }),
    ("runtime_revision", HEX64_SCHEMA),
];

const fn obj(
    properties: &'static [(&'static str, PropSchema)],
    required: &'static [&'static str],
    allow_scope: bool,
) -> ObjectSchema {
    ObjectSchema {
        properties,
        required,
        allow_scope,
    }
}

/// Resolve a native Pi tool name to its backend op name after validating against `NATIVE_BY_NAME[name].inputSchema`.
pub fn resolve_and_validate_native_tool(
    name: &str,
    params: &Map<String, Value>,
) -> Result<Option<&'static str>, AgentError> {
    let (op, schema) = match name {
        "subagents_spawn_agent" => ("spawn", obj(SPAWN_PROPS, &["task"], false)),
        "subagents_wait_agent" => ("wait", obj(WAIT_PROPS, &[], false)),
        "subagents_list_agents" => ("list", obj(LIST_PROPS, &[], false)),
        "subagents_inspect_agent" => ("inspect", obj(INSPECT_PROPS, &["agent_id"], false)),
        "subagents_agent_result" => ("result", obj(RESULT_PROPS, &[], false)),
        "subagents_answer_agent" => ("answer", obj(ANSWER_PROPS, &["agent_id", "answer"], false)),
        "subagents_send_message" => ("message", obj(MESSAGE_PROPS, &["agent_id", "message"], false)),
        "subagents_followup_task" => ("followup", obj(MESSAGE_PROPS, &["agent_id", "message"], false)),
        "subagents_interrupt_agent" => ("soft_interrupt", obj(INTERRUPT_PROPS, &["agent_id"], false)),
        _ => return Ok(None),
    };
    validate_object(params, &schema, "arguments")?;
    Ok(Some(op))
}

const OP_SCOPE_OPEN: ObjectSchema = obj(&[("cwd", S_SCHEMA), ("label", S_SCHEMA)], &["cwd"], true);
const OP_SEND: ObjectSchema = obj(
    &[
        ("agent_id", LABEL_SCHEMA),
        ("request_id", ID_SCHEMA),
        ("message", TEXT_SCHEMA),
        ("mode", SEND_MODE_SCHEMA),
        ("interrupt", PropSchema::Bool),
    ],
    &["agent_id", "request_id", "message"],
    true,
);
const OP_CLOSE: ObjectSchema = obj(
    &[
        ("agent_id", LABEL_SCHEMA),
        ("request_id", ID_SCHEMA),
        ("confirm_cleanup", PropSchema::Int { min: 1, max: i64::MAX }),
    ],
    &["agent_id", "request_id"],
    true,
);
const OP_RESPAWN: ObjectSchema = obj(MESSAGE_PROPS, &["agent_id", "request_id"], true);
const OP_PI_WATCH: ObjectSchema = obj(&[("after", PropSchema::str_any(0, 64))], &["scope"], true);
const OP_PI_VIEW: ObjectSchema = obj(
    &[
        ("agent_id", LABEL_SCHEMA),
        ("after", PropSchema::Int { min: 0, max: MAX_SAFE_INT }),
    ],
    &["scope", "agent_id"],
    true,
);
const OP_PI_CLAIM: ObjectSchema = obj(
    &[("events", PropSchema::ArrayOf { item: &EVENT_HASH_SCHEMA, max_items: 20 })],
    &["scope"],
    true,
);
const OP_PI_RECEIPT: ObjectSchema = obj(&[("receipt", ID_SCHEMA)], &["scope", "receipt"], true);
const OP_PI_DETACH: ObjectSchema = obj(&[], &["scope"], true);
const QUESTION_SCHEMA: ObjectSchema = obj(
    &[
        ("id", S_SCHEMA),
        ("agent_id", ID_SCHEMA),
        ("run_id", ID_SCHEMA),
        ("generation", PropSchema::Int { min: 0, max: i64::MAX }),
    ],
    &["id", "agent_id", "run_id", "generation"],
    false,
);

pub fn validate_question(value: &Value) -> Result<(), AgentError> {
    let obj_map = value.as_object().ok_or_else(|| invalid("arguments must be object"))?;
    validate_object(obj_map, &QUESTION_SCHEMA, "arguments")
}

/// Exact parity with `metis_subagent.schema.validate_op(op, p)`.
pub fn validate_op(op: &str, params: &Map<String, Value>) -> Result<(), AgentError> {
    let by_op = match op {
        "spawn" => Some(obj(SPAWN_PROPS, &["request_id", "task"], true)),
        "wait" => Some(obj(WAIT_PROPS, &[], true)),
        "list" => Some(obj(LIST_PROPS, &[], true)),
        "inspect" => Some(obj(INSPECT_PROPS, &["agent_id"], true)),
        "result" => Some(obj(RESULT_PROPS, &[], true)),
        "answer" => Some(obj(ANSWER_PROPS, &["agent_id", "request_id", "ui_request_id", "answer"], true)),
        "message" | "followup" => Some(obj(MESSAGE_PROPS, &["agent_id", "request_id", "message"], true)),
        "soft_interrupt" | "interrupt" => Some(obj(INTERRUPT_PROPS, &["agent_id", "request_id"], true)),
        "scope_open" => Some(OP_SCOPE_OPEN),
        "send" => Some(OP_SEND),
        "close" => Some(OP_CLOSE),
        "respawn" => Some(OP_RESPAWN),
        _ => None,
    };
    if let Some(schema) = by_op {
        validate_object(params, &schema, "arguments")?;
        if op != "scope_open" && !crate::process::is_truthy(params.get("scope")) {
            return Err(invalid(
                "scope is required; call pi_context first, or pass scope explicitly, or pass cwd to subagents_spawn_agent",
            ));
        }
        return Ok(());
    }
    match op {
        "pi_watch" => validate_object(params, &OP_PI_WATCH, "arguments"),
        "pi_view" => validate_object(params, &OP_PI_VIEW, "arguments"),
        "pi_claim" => validate_object(params, &OP_PI_CLAIM, "arguments"),
        "pi_observe" | "pi_release" | "pi_uncertain" => validate_object(params, &OP_PI_RECEIPT, "arguments"),
        "pi_detach" => validate_object(params, &OP_PI_DETACH, "arguments"),
        "shutdown" => {
            let if_idle = crate::process::is_truthy(params.get("if_idle"));
            let required: &[&str] = if if_idle { &["expected_pid", "runtime_revision"] } else { &[] };
            validate_object(params, &obj(SHUTDOWN_PROPS, required, false), "arguments")?;
            if if_idle && crate::process::is_truthy(params.get("force")) {
                return Err(invalid("Idle handoff cannot force shutdown"));
            }
            Ok(())
        }
        "ping" | "doctor" | "scope_list" => Ok(()),
        _ => Err(AgentError::new("unknown_operation", "Unknown operation")),
    }
}
