//! Reconstruct an old dedup alias only from the call/result pair on its branch.
use anyhow::Result;
use rustc_hash::{FxHashMap, FxHashSet};
use serde::{Deserialize, Serialize};
use serde_json::value::{RawValue, to_raw_value};

use crate::condense_engine::{ParsedDedupAlias, format_occ_key};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Message<'a> {
    role: String,
    timestamp: Option<f64>,
    tool_call_id: Option<String>,
    #[serde(default)]
    is_error: bool,
    details: Option<Details>,
    #[serde(borrow)]
    content: Option<&'a RawValue>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Details {
    metis_nested: Option<Nested>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Nested {
    protected: bool,
    has_error: bool,
    archive_failed: bool,
    unfinished: bool,
}

#[derive(Deserialize)]
struct Block<'a> {
    #[serde(rename = "type")]
    kind: String,
    id: Option<String>,
    name: Option<String>,
    #[serde(borrow)]
    input: Option<&'a RawValue>,
    #[serde(borrow)]
    args: Option<&'a RawValue>,
    #[serde(borrow)]
    arguments: Option<&'a RawValue>,
    #[serde(borrow)]
    text: Option<&'a RawValue>,
}

fn blocks(raw: Option<&RawValue>) -> Vec<Block<'_>> {
    raw.and_then(|raw| serde_json::from_str(raw.get()).ok())
        .unwrap_or_default()
}

pub(crate) struct AliasSources<'a> {
    wanted_keys: FxHashSet<&'a str>,
    wanted_ids: FxHashSet<&'a str>,
    turn_index: i64,
    turn_timestamp: f64,
    calls: FxHashMap<String, (String, Option<Box<RawValue>>)>,
    pub records: FxHashMap<String, Box<RawValue>>,
}

impl<'a> AliasSources<'a> {
    pub fn new(aliases: &'a [ParsedDedupAlias]) -> Self {
        Self {
            wanted_keys: aliases.iter().map(|alias| alias.new_key.as_str()).collect(),
            wanted_ids: aliases.iter().map(|alias| alias.new_id.as_str()).collect(),
            turn_index: -1,
            turn_timestamp: 0.0,
            calls: FxHashMap::default(),
            records: FxHashMap::default(),
        }
    }

    pub fn read(&mut self, row: &[u8]) -> Result<()> {
        #[derive(Deserialize)]
        struct Entry<'a> {
            #[serde(borrow)]
            message: Option<Message<'a>>,
        }
        let Some(mut message) = serde_json::from_slice::<Entry>(row)
            .ok()
            .and_then(|entry| entry.message)
        else {
            return Ok(());
        };
        if message.role == "assistant" {
            self.turn_index += 1;
            self.turn_timestamp = message.timestamp.unwrap_or_default();
            self.calls.clear();
            for block in blocks(message.content)
                .into_iter()
                .filter(|block| block.kind == "toolCall")
            {
                if let (Some(id), Some(name)) = (block.id, block.name)
                    && self.wanted_ids.contains(id.as_str())
                {
                    let args = block
                        .input
                        .or(block.args)
                        .or(block.arguments)
                        .map(RawValue::to_owned);
                    self.calls.entry(id).or_insert((name, args));
                }
            }
        } else if message.role == "toolResult" {
            if let Some(id) = message.tool_call_id.take()
                && let Some((name, args)) = self.calls.remove(&id)
            {
                let key = format_occ_key(&id, message.timestamp);
                if self.wanted_keys.contains(key.as_str()) {
                    let record = self.record(&id, name, args, message)?;
                    self.records.insert(key, record);
                }
            }
        }
        Ok(())
    }

    fn record(
        &self,
        id: &str,
        name: String,
        args: Option<Box<RawValue>>,
        message: Message<'_>,
    ) -> Result<Box<RawValue>> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Record<'a> {
            tool_call_id: &'a str,
            tool_name: String,
            #[serde(skip_serializing_if = "Option::is_none")]
            result_timestamp: Option<f64>,
            turn_index: i64,
            timestamp: f64,
            is_error: bool,
            nested_protected: bool,
            args: Box<RawValue>,
            result_text: Box<RawValue>,
        }
        // Join already validated JSON string tokens without losing UTF-16 units.
        let mut text = String::from("\"");
        let blocks = blocks(message.content);
        for (index, value) in blocks
            .iter()
            .filter(|block| block.kind == "text")
            .filter_map(|block| block.text)
            .map(RawValue::get)
            .filter_map(|text| text.strip_prefix('"')?.strip_suffix('"'))
            .enumerate()
        {
            if index > 0 {
                text.push_str("\\n");
            }
            text.push_str(value);
        }
        text.push('"');
        let nested = message
            .details
            .and_then(|details| details.metis_nested)
            .unwrap_or_default();
        Ok(to_raw_value(&Record {
            tool_call_id: id,
            tool_name: name,
            result_timestamp: message.timestamp,
            turn_index: self.turn_index,
            timestamp: self.turn_timestamp,
            is_error: message.is_error || nested.has_error,
            nested_protected: nested.protected
                || nested.has_error
                || nested.archive_failed
                || nested.unfinished,
            args: args.unwrap_or(RawValue::from_string("{}".into())?),
            result_text: RawValue::from_string(text)?,
        })?)
    }
}
