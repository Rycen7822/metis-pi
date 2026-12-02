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

struct ObjectSchema {
    properties: &'static [(&'static str, PropSchema)],
    required: &'static [&'static str],
}

const S_SCHEMA: PropSchema = PropSchema::Str {
    min_len: 0,
    max_len: 65_536,
    pattern: StrPattern::Any,
    max_bytes: None,
    enum_vals: None,
};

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

const ACCESS_SCHEMA: PropSchema = PropSchema::Str {
    min_len: 0,
    max_len: 65_536,
    pattern: StrPattern::Any,
    max_bytes: None,
    enum_vals: Some(&["read", "write"]),
};

const WAIT_MODE_SCHEMA: PropSchema = PropSchema::Str {
    min_len: 0,
    max_len: 65_536,
    pattern: StrPattern::Any,
    max_bytes: None,
    enum_vals: Some(&["any", "all"]),
};

const SORT_SCHEMA: PropSchema = PropSchema::Str {
    min_len: 0,
    max_len: 65_536,
    pattern: StrPattern::Any,
    max_bytes: None,
    enum_vals: Some(&["updated", "created"]),
};

const DETAIL_SCHEMA: PropSchema = PropSchema::Str {
    min_len: 0,
    max_len: 65_536,
    pattern: StrPattern::Any,
    max_bytes: None,
    enum_vals: Some(&["tools", "full"]),
};

const SEND_MODE_SCHEMA: PropSchema = PropSchema::Str {
    min_len: 0,
    max_len: 65_536,
    pattern: StrPattern::Any,
    max_bytes: None,
    enum_vals: Some(&["send", "steer", "follow_up"]),
};

const EVENT_HASH_SCHEMA: PropSchema = PropSchema::Str {
    min_len: 64,
    max_len: 64,
    pattern: StrPattern::Any,
    max_bytes: None,
    enum_vals: None,
};

const HEX64_SCHEMA: PropSchema = PropSchema::Str {
    min_len: 0,
    max_len: 65_536,
    pattern: StrPattern::Hex64,
    max_bytes: None,
    enum_vals: None,
};

const MAX_SAFE_INT: i64 = (1_i64 << 53) - 1;
const MAX_I32: i64 = (1_i64 << 31) - 1;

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
            let s = value
                .as_str()
                .ok_or_else(|| AgentError::new("invalid_argument", format!("{path} must be string")))?;
            if let Some(allowed) = enum_vals {
                if !allowed.contains(&s) {
                    return Err(AgentError::new(
                        "invalid_argument",
                        format!("{path} is not an allowed value"),
                    ));
                }
            }
            let char_len = s.chars().count();
            if char_len < *min_len || char_len > *max_len || s.contains('\0') {
                return Err(AgentError::new(
                    "invalid_argument",
                    format!("{path} has invalid length or contains NUL"),
                ));
            }
            let pat_ok = match pattern {
                StrPattern::Any => true,
                StrPattern::NonWhitespace => s.chars().any(|c| !c.is_whitespace()),
                StrPattern::Identifier => is_identifier(s),
                StrPattern::Hex64 => is_hex64(s),
            };
            if !pat_ok {
                return Err(AgentError::new(
                    "invalid_argument",
                    format!("{path} has invalid characters"),
                ));
            }
            if let Some(limit) = max_bytes {
                if s.trim().is_empty() || s.contains('\0') {
                    return Err(AgentError::new(
                        "invalid_argument",
                        format!("{path} must be nonempty text without NUL"),
                    ));
                }
                if s.len() > *limit {
                    return Err(AgentError::new(
                        "invalid_argument",
                        format!("{path} exceeds {limit} UTF-8 bytes"),
                    ));
                }
            }
            Ok(())
        }
        PropSchema::Int { min, max } => {
            let n = value
                .as_i64()
                .ok_or_else(|| AgentError::new("invalid_argument", format!("{path} must be integer")))?;
            if n < *min || n > *max {
                return Err(AgentError::new("invalid_argument", format!("{path} out of range")));
            }
            Ok(())
        }
        PropSchema::Bool => {
            if !value.is_boolean() {
                return Err(AgentError::new("invalid_argument", format!("{path} must be boolean")));
            }
            Ok(())
        }
        PropSchema::StrOrBool => {
            if value.is_boolean() {
                return Ok(());
            }
            if let Some(s) = value.as_str() {
                let char_len = s.chars().count();
                if char_len <= 65_536 && !s.contains('\0') {
                    return Ok(());
                }
            }
            Err(AgentError::new(
                "invalid_argument",
                format!("{path} has an unsupported type"),
            ))
        }
        PropSchema::ArrayOf { item, max_items } => {
            let arr = value
                .as_array()
                .ok_or_else(|| AgentError::new("invalid_argument", format!("{path} must be array")))?;
            if arr.len() > *max_items {
                return Err(AgentError::new(
                    "invalid_argument",
                    format!("{path} has too many items"),
                ));
            }
            let item_path = format!("{path}[]");
            for elem in arr {
                validate_prop(elem, item, &item_path)?;
            }
            Ok(())
        }
    }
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
        return Err(AgentError::new(
            "invalid_argument",
            format!("Missing {path}: {missing:?}"),
        ));
    }
    let mut unknown: Vec<&str> = obj
        .keys()
        .map(String::as_str)
        .filter(|k| !schema.properties.iter().any(|(pk, _)| pk == k))
        .collect();
    if !unknown.is_empty() {
        unknown.sort();
        return Err(AgentError::new(
            "invalid_argument",
            format!("Unknown {path}: {unknown:?}"),
        ));
    }
    for (k, v) in obj {
        if let Some((_, prop_schema)) = schema.properties.iter().find(|(pk, _)| pk == &k.as_str()) {
            validate_prop(v, prop_schema, &format!("{path}.{k}"))?;
        }
    }
    Ok(())
}

// --- Native tool definitions (inputSchema omits `scope` and drops `scope`/`request_id`/`ui_request_id` from required) ---

const NATIVE_SPAWN: ObjectSchema = ObjectSchema {
    properties: &[
        ("request_id", ID_SCHEMA),
        ("cwd", S_SCHEMA),
        ("task", TEXT_SCHEMA),
        ("name", LABEL_SCHEMA),
        ("profile", S_SCHEMA),
        ("model", S_SCHEMA),
        ("thinking", LABEL_SCHEMA),
        ("access", ACCESS_SCHEMA),
        ("idle_timeout_seconds", PropSchema::Int { min: 1, max: 604_800 }),
    ],
    required: &["task"],
};

const NATIVE_WAIT: ObjectSchema = ObjectSchema {
    properties: &[
        ("run_ids", PropSchema::ArrayOf { item: &ID_SCHEMA, max_items: 100 }),
        ("agent_ids", PropSchema::ArrayOf { item: &LABEL_SCHEMA, max_items: 100 }),
        ("mode", WAIT_MODE_SCHEMA),
        ("timeout_seconds", PropSchema::Int { min: 0, max: MAX_WAIT_SECONDS as i64 }),
    ],
    required: &[],
};

const NATIVE_LIST: ObjectSchema = ObjectSchema {
    properties: &[
        ("limit", PropSchema::Int { min: 1, max: 50 }),
        ("query", PropSchema::Str {
            min_len: 0,
            max_len: LABEL_MAX_CHARS,
            pattern: StrPattern::Any,
            max_bytes: None,
            enum_vals: None,
        }),
        ("sort", SORT_SCHEMA),
        ("offset", PropSchema::Int { min: 0, max: MAX_I32 }),
    ],
    required: &[],
};

const NATIVE_INSPECT: ObjectSchema = ObjectSchema {
    properties: &[
        ("agent_id", LABEL_SCHEMA),
        ("after", PropSchema::Int { min: 0, max: i64::MAX }),
        ("limit", PropSchema::Int { min: 1, max: 100 }),
        ("max_bytes", PropSchema::Int { min: 1024, max: 16_384 }),
        ("detail", DETAIL_SCHEMA),
    ],
    required: &["agent_id"],
};

const NATIVE_RESULT: ObjectSchema = ObjectSchema {
    properties: &[
        ("run_id", ID_SCHEMA),
        ("agent_id", LABEL_SCHEMA),
        ("offset", PropSchema::Int { min: 0, max: i64::MAX }),
        ("max_bytes", PropSchema::Int { min: 256, max: 16_384 }),
    ],
    required: &[],
};

const NATIVE_ANSWER: ObjectSchema = ObjectSchema {
    properties: &[
        ("agent_id", LABEL_SCHEMA),
        ("request_id", ID_SCHEMA),
        ("ui_request_id", S_SCHEMA),
        ("answer", PropSchema::StrOrBool),
    ],
    required: &["agent_id", "answer"],
};

const NATIVE_MESSAGE: ObjectSchema = ObjectSchema {
    properties: &[
        ("agent_id", LABEL_SCHEMA),
        ("request_id", ID_SCHEMA),
        ("message", TEXT_SCHEMA),
    ],
    required: &["agent_id", "message"],
};

const NATIVE_INTERRUPT: ObjectSchema = ObjectSchema {
    properties: &[
        ("agent_id", LABEL_SCHEMA),
        ("request_id", ID_SCHEMA),
    ],
    required: &["agent_id"],
};

/// Resolve a native Pi tool name to its backend op name after validating against `NATIVE_BY_NAME[name].inputSchema`.
pub fn resolve_and_validate_native_tool(name: &str, params: &Map<String, Value>) -> Result<Option<&'static str>, AgentError> {
    let (op, schema) = match name {
        "subagents_spawn_agent" => ("spawn", &NATIVE_SPAWN),
        "subagents_wait_agent" => ("wait", &NATIVE_WAIT),
        "subagents_list_agents" => ("list", &NATIVE_LIST),
        "subagents_inspect_agent" => ("inspect", &NATIVE_INSPECT),
        "subagents_agent_result" => ("result", &NATIVE_RESULT),
        "subagents_answer_agent" => ("answer", &NATIVE_ANSWER),
        "subagents_send_message" => ("message", &NATIVE_MESSAGE),
        "subagents_followup_task" => ("followup", &NATIVE_MESSAGE),
        "subagents_interrupt_agent" => ("soft_interrupt", &NATIVE_INTERRUPT),
        _ => return Ok(None),
    };
    validate_object(params, schema, "arguments")?;
    Ok(Some(op))
}

// --- Backend op schemas (`BY_OP`, `HOST_OPS`, `shutdown`, `DIAGNOSTICS`) ---

const OP_SPAWN: ObjectSchema = ObjectSchema {
    properties: &[
        ("scope", ID_SCHEMA),
        ("request_id", ID_SCHEMA),
        ("cwd", S_SCHEMA),
        ("task", TEXT_SCHEMA),
        ("name", LABEL_SCHEMA),
        ("profile", S_SCHEMA),
        ("model", S_SCHEMA),
        ("thinking", LABEL_SCHEMA),
        ("access", ACCESS_SCHEMA),
        ("idle_timeout_seconds", PropSchema::Int { min: 1, max: 604_800 }),
    ],
    required: &["request_id", "task"],
};

const OP_WAIT: ObjectSchema = ObjectSchema {
    properties: &[
        ("scope", ID_SCHEMA),
        ("run_ids", PropSchema::ArrayOf { item: &ID_SCHEMA, max_items: 100 }),
        ("agent_ids", PropSchema::ArrayOf { item: &LABEL_SCHEMA, max_items: 100 }),
        ("mode", WAIT_MODE_SCHEMA),
        ("timeout_seconds", PropSchema::Int { min: 0, max: MAX_WAIT_SECONDS as i64 }),
    ],
    required: &[],
};

const OP_LIST: ObjectSchema = ObjectSchema {
    properties: &[
        ("scope", ID_SCHEMA),
        ("limit", PropSchema::Int { min: 1, max: 50 }),
        ("query", PropSchema::Str {
            min_len: 0,
            max_len: LABEL_MAX_CHARS,
            pattern: StrPattern::Any,
            max_bytes: None,
            enum_vals: None,
        }),
        ("sort", SORT_SCHEMA),
        ("offset", PropSchema::Int { min: 0, max: MAX_I32 }),
    ],
    required: &[],
};

const OP_INSPECT: ObjectSchema = ObjectSchema {
    properties: &[
        ("scope", ID_SCHEMA),
        ("agent_id", LABEL_SCHEMA),
        ("after", PropSchema::Int { min: 0, max: i64::MAX }),
        ("limit", PropSchema::Int { min: 1, max: 100 }),
        ("max_bytes", PropSchema::Int { min: 1024, max: 16_384 }),
        ("detail", DETAIL_SCHEMA),
    ],
    required: &["agent_id"],
};

const OP_RESULT: ObjectSchema = ObjectSchema {
    properties: &[
        ("scope", ID_SCHEMA),
        ("run_id", ID_SCHEMA),
        ("agent_id", LABEL_SCHEMA),
        ("offset", PropSchema::Int { min: 0, max: i64::MAX }),
        ("max_bytes", PropSchema::Int { min: 256, max: 16_384 }),
    ],
    required: &[],
};

const OP_ANSWER: ObjectSchema = ObjectSchema {
    properties: &[
        ("scope", ID_SCHEMA),
        ("agent_id", LABEL_SCHEMA),
        ("request_id", ID_SCHEMA),
        ("ui_request_id", S_SCHEMA),
        ("answer", PropSchema::StrOrBool),
    ],
    required: &["agent_id", "request_id", "ui_request_id", "answer"],
};

const OP_MESSAGE: ObjectSchema = ObjectSchema {
    properties: &[
        ("scope", ID_SCHEMA),
        ("agent_id", LABEL_SCHEMA),
        ("request_id", ID_SCHEMA),
        ("message", TEXT_SCHEMA),
    ],
    required: &["agent_id", "request_id", "message"],
};

const OP_SOFT_INTERRUPT: ObjectSchema = ObjectSchema {
    properties: &[
        ("scope", ID_SCHEMA),
        ("agent_id", LABEL_SCHEMA),
        ("request_id", ID_SCHEMA),
    ],
    required: &["agent_id", "request_id"],
};

const OP_SCOPE_OPEN: ObjectSchema = ObjectSchema {
    properties: &[
        ("cwd", S_SCHEMA),
        ("scope", ID_SCHEMA),
        ("label", S_SCHEMA),
    ],
    required: &["cwd"],
};

const OP_SEND: ObjectSchema = ObjectSchema {
    properties: &[
        ("scope", ID_SCHEMA),
        ("agent_id", LABEL_SCHEMA),
        ("request_id", ID_SCHEMA),
        ("message", TEXT_SCHEMA),
        ("mode", SEND_MODE_SCHEMA),
        ("interrupt", PropSchema::Bool),
    ],
    required: &["agent_id", "request_id", "message"],
};

const OP_CLOSE: ObjectSchema = ObjectSchema {
    properties: &[
        ("scope", ID_SCHEMA),
        ("agent_id", LABEL_SCHEMA),
        ("request_id", ID_SCHEMA),
        ("confirm_cleanup", PropSchema::Int { min: 1, max: i64::MAX }),
    ],
    required: &["agent_id", "request_id"],
};

const OP_RESPAWN: ObjectSchema = ObjectSchema {
    properties: &[
        ("scope", ID_SCHEMA),
        ("agent_id", LABEL_SCHEMA),
        ("request_id", ID_SCHEMA),
        ("message", TEXT_SCHEMA),
    ],
    required: &["agent_id", "request_id"],
};

const OP_PI_WATCH: ObjectSchema = ObjectSchema {
    properties: &[
        ("scope", ID_SCHEMA),
        ("after", PropSchema::Str {
            min_len: 0,
            max_len: 64,
            pattern: StrPattern::Any,
            max_bytes: None,
            enum_vals: None,
        }),
    ],
    required: &["scope"],
};

const OP_PI_VIEW: ObjectSchema = ObjectSchema {
    properties: &[
        ("scope", ID_SCHEMA),
        ("agent_id", LABEL_SCHEMA),
        ("after", PropSchema::Int { min: 0, max: MAX_SAFE_INT }),
    ],
    required: &["scope", "agent_id"],
};

const OP_PI_CLAIM: ObjectSchema = ObjectSchema {
    properties: &[
        ("scope", ID_SCHEMA),
        ("events", PropSchema::ArrayOf { item: &EVENT_HASH_SCHEMA, max_items: 20 }),
    ],
    required: &["scope"],
};

const OP_PI_RECEIPT: ObjectSchema = ObjectSchema {
    properties: &[
        ("scope", ID_SCHEMA),
        ("receipt", ID_SCHEMA),
    ],
    required: &["scope", "receipt"],
};

const OP_PI_DETACH: ObjectSchema = ObjectSchema {
    properties: &[("scope", ID_SCHEMA)],
    required: &["scope"],
};

const OP_SHUTDOWN_PLAIN: ObjectSchema = ObjectSchema {
    properties: &[
        ("force", PropSchema::Bool),
        ("if_idle", PropSchema::Bool),
        ("expected_pid", PropSchema::Int { min: 1, max: MAX_SAFE_INT }),
        ("runtime_revision", HEX64_SCHEMA),
    ],
    required: &[],
};

const OP_SHUTDOWN_IDLE: ObjectSchema = ObjectSchema {
    properties: &[
        ("force", PropSchema::Bool),
        ("if_idle", PropSchema::Bool),
        ("expected_pid", PropSchema::Int { min: 1, max: MAX_SAFE_INT }),
        ("runtime_revision", HEX64_SCHEMA),
    ],
    required: &["expected_pid", "runtime_revision"],
};

const QUESTION_SCHEMA: ObjectSchema = ObjectSchema {
    properties: &[
        ("id", S_SCHEMA),
        ("agent_id", ID_SCHEMA),
        ("run_id", ID_SCHEMA),
        ("generation", PropSchema::Int { min: 0, max: i64::MAX }),
    ],
    required: &["id", "agent_id", "run_id", "generation"],
};

pub fn validate_question(value: &Value) -> Result<(), AgentError> {
    let obj = value
        .as_object()
        .ok_or_else(|| AgentError::new("invalid_argument", "arguments must be object"))?;
    validate_object(obj, &QUESTION_SCHEMA, "arguments")
}

/// Exact parity with `metis_subagent.schema.validate_op(op, p)`.
pub fn validate_op(op: &str, params: &Map<String, Value>) -> Result<(), AgentError> {
    let by_op_schema = match op {
        "spawn" => Some(&OP_SPAWN),
        "wait" => Some(&OP_WAIT),
        "list" => Some(&OP_LIST),
        "inspect" => Some(&OP_INSPECT),
        "result" => Some(&OP_RESULT),
        "answer" => Some(&OP_ANSWER),
        "message" | "followup" => Some(&OP_MESSAGE),
        "soft_interrupt" | "interrupt" => Some(&OP_SOFT_INTERRUPT),
        "scope_open" => Some(&OP_SCOPE_OPEN),
        "send" => Some(&OP_SEND),
        "close" => Some(&OP_CLOSE),
        "respawn" => Some(&OP_RESPAWN),
        _ => None,
    };
    if let Some(schema) = by_op_schema {
        validate_object(params, schema, "arguments")?;
        if op != "scope_open" && !crate::process::is_truthy(params.get("scope")) {
            return Err(AgentError::new(
                "invalid_argument",
                "scope is required; call pi_context first, or pass scope explicitly, or pass cwd to subagents_spawn_agent",
            ));
        }
        return Ok(());
    }
    match op {
        "pi_watch" => validate_object(params, &OP_PI_WATCH, "arguments"),
        "pi_view" => validate_object(params, &OP_PI_VIEW, "arguments"),
        "pi_claim" => validate_object(params, &OP_PI_CLAIM, "arguments"),
        "pi_observe" | "pi_release" | "pi_uncertain" => {
            validate_object(params, &OP_PI_RECEIPT, "arguments")
        }
        "pi_detach" => validate_object(params, &OP_PI_DETACH, "arguments"),
        "shutdown" => {
            let if_idle = crate::process::is_truthy(params.get("if_idle"));
            let schema = if if_idle {
                &OP_SHUTDOWN_IDLE
            } else {
                &OP_SHUTDOWN_PLAIN
            };
            validate_object(params, schema, "arguments")?;
            if if_idle && crate::process::is_truthy(params.get("force")) {
                return Err(AgentError::new(
                    "invalid_argument",
                    "Idle handoff cannot force shutdown",
                ));
            }
            Ok(())
        }
        "ping" | "doctor" | "scope_list" => Ok(()),
        _ => Err(AgentError::new("unknown_operation", "Unknown operation")),
    }
}
