mod condense_engine;
mod condense_index;
mod condense_legacy;
mod mtsx_reader;

use metis_helper::result_hash;

use std::io::{self, BufRead, BufWriter, Write};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};

fn main() -> Result<()> {
    ensure!(
        std::env::args_os().len() == 1,
        "metis_condense takes no arguments"
    );
    #[derive(Deserialize)]
    struct RequestHead {
        id: Value,
        op: String,
    }

    #[derive(Serialize)]
    struct IndexReply {
        id: Value,
        ok: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        result: Option<Box<RawValue>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    }

    let mut input = io::stdin().lock();
    let mut output = BufWriter::new(io::stdout().lock());
    let mut index = condense_index::CondenseIndex::default();
    let mut line = String::new();
    loop {
        line.clear();
        if input.read_line(&mut line)? == 0 {
            break;
        }
        let req = serde_json::from_str::<RequestHead>(&line);
        let (id, result) = match req {
            Ok(req) if req.op == "shutdown" => break,
            Ok(req) => (req.id, index.dispatch(&req.op, &line)),
            Err(error) => (Value::Null, Err(error.into())),
        };
        let answer = match result {
            Ok(value) => IndexReply {
                id,
                ok: true,
                result: Some(value),
                error: None,
            },
            Err(error) => IndexReply {
                id,
                ok: false,
                result: None,
                error: Some(format!("{error:#}")),
            },
        };
        serde_json::to_writer(&mut output, &answer)?;
        output.write_all(b"\n")?;
        output.flush()?;
        if line.capacity() > 64 * 1024 {
            line = String::new();
        }
    }
    Ok(())
}
