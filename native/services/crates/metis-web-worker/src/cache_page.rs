use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::PathBuf;

const MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_PAGE_UNITS: usize = 200_000;
const MAX_METADATA_UNITS: usize = 8192;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CachePageRequest {
    path: PathBuf,
    result_id: String,
    timestamp: f64,
    dev: String,
    ino: String,
    size: u64,
    offset: usize,
    limit: usize,
}

#[derive(Deserialize)]
struct CachedFetch<'a> {
    id: &'a str,
    #[serde(rename = "type")]
    kind: &'a str,
    timestamp: f64,
    #[serde(borrow)]
    urls: [CachedUrl<'a>; 1],
}

#[derive(Deserialize)]
struct CachedUrl<'a> {
    #[serde(borrow)]
    url: Cow<'a, str>,
    #[serde(borrow)]
    title: Cow<'a, str>,
    #[serde(borrow)]
    content: Cow<'a, str>,
    #[serde(rename = "error")]
    _error: (),
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CachePage<'a> {
    url: &'a str,
    title: &'a str,
    content_length: usize,
    #[serde(flatten)]
    slice: PageSlice<'a>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
enum PageSlice<'a> {
    Text(Cow<'a, str>),
    Utf16Le(String),
}

fn slice(content: &str, offset: usize, limit: usize) -> Result<(usize, PageSlice<'_>), String> {
    if content.is_ascii() {
        let end = (offset + limit).min(content.len());
        let page = content
            .get(offset..end)
            .ok_or("Cache page offset is out of range")?;
        return Ok((content.len(), PageSlice::Text(Cow::Borrowed(page))));
    }
    let end = offset + limit;
    let mut units = Vec::with_capacity(limit);
    let mut length = 0;
    for unit in content.encode_utf16() {
        if (offset..end).contains(&length) {
            units.push(unit);
        }
        length += 1;
    }
    if offset > length {
        return Err("Cache page offset is out of range".into());
    }
    let page = match String::from_utf16(&units) {
        Ok(text) => PageSlice::Text(Cow::Owned(text)),
        // JS slice offsets are UTF-16 code units, so a boundary may split an astral character.
        Err(_) => PageSlice::Utf16Le(
            STANDARD.encode(
                units
                    .into_iter()
                    .flat_map(u16::to_le_bytes)
                    .collect::<Vec<_>>(),
            ),
        ),
    };
    Ok((length, page))
}

pub(crate) fn read_page(req: CachePageRequest) -> Result<serde_json::Value, String> {
    let id = req.result_id.as_bytes();
    if id.is_empty()
        || !id
            .iter()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_'))
        || !req.path.is_absolute()
        || req.path.file_name().and_then(|name| name.to_str())
            != Some(&format!("{}.json", req.result_id))
        || req
            .path
            .parent()
            .and_then(|dir| dir.file_name())
            .and_then(|name| name.to_str())
            != Some("web-search-cache")
        || req.size > MAX_FILE_BYTES
        || req.offset as u64 > req.size
        || !(1..=MAX_PAGE_UNITS).contains(&req.limit)
    {
        return Err("Invalid cache page request".into());
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&req.path)
        .map_err(|e| format!("Could not open fetch cache: {e}"))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("Could not stat fetch cache: {e}"))?;
    if !meta.is_file()
        || meta.len() != req.size
        || req.dev.parse::<u64>() != Ok(meta.dev())
        || req.ino.parse::<u64>() != Ok(meta.ino())
        || meta.mode() & 0o777 != 0o600
    {
        return Err("Fetch cache file changed while opening".into());
    }
    let mut bytes = Vec::with_capacity(req.size as usize);
    file.take(req.size + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("Could not read fetch cache: {e}"))?;
    if bytes.len() as u64 != req.size {
        return Err("Fetch cache file changed while reading".into());
    }

    let cached: CachedFetch<'_> =
        serde_json::from_slice(&bytes).map_err(|_| "Unsupported fetch cache entry")?;
    let [entry] = cached.urls;
    if cached.id != req.result_id
        || cached.kind != "fetch"
        || cached.timestamp != req.timestamp
        || entry.url.encode_utf16().count() > MAX_METADATA_UNITS
        || entry.title.encode_utf16().count() > MAX_METADATA_UNITS
    {
        return Err("Unsupported fetch cache entry".into());
    }
    let (content_length, slice) = slice(&entry.content, req.offset, req.limit)?;
    serde_json::to_value(CachePage {
        url: &entry.url,
        title: &entry.title,
        content_length,
        slice,
    })
    .map_err(|e| format!("Could not serialize cache page: {e}"))
}
