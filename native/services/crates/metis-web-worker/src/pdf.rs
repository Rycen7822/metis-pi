use flate2::read::{DeflateDecoder, ZlibDecoder};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io::Read;
use std::sync::Arc;

const MAX_STREAM_DECOMPRESSED_BYTES: usize = 32 * 1024 * 1024;
const MAX_TOTAL_DECOMPRESSED_BYTES: usize = 128 * 1024 * 1024;
const MAX_CONTENT_BYTES: usize = 32 * 1024 * 1024;
const MAX_RECURSION: usize = 64;
const MAX_FORM_DEPTH: usize = 8;
const MAX_FORM_INVOCATIONS: usize = 4_096;
const MAX_CONTENT_OPS: usize = 500_000;
const MAX_CMAP_RANGE: u32 = 65_536;
const MAX_CMAP_STREAM_BYTES: usize = 4 * 1024 * 1024;
const MAX_CMAP_TOKENS: usize = 500_000;
const MAX_CMAP_EXPANDED_BYTES: usize = 8 * 1024 * 1024;
const MAX_TOTAL_CMAP_EXPANDED_BYTES: usize = 32 * 1024 * 1024;
const MAX_FONT_CACHE_ENTRIES: usize = 128;
const MAX_TOUNICODE_CACHE_ENTRIES: usize = 64;
const MAX_CMAP_CACHE_BYTES: usize = 8 * 1024 * 1024;
const IDENTITY_MATRIX: [f64; 6] = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];

fn mat_mul(m1: [f64; 6], m2: [f64; 6]) -> [f64; 6] {
    [
        m1[0] * m2[0] + m1[1] * m2[2],
        m1[0] * m2[1] + m1[1] * m2[3],
        m1[2] * m2[0] + m1[3] * m2[2],
        m1[2] * m2[1] + m1[3] * m2[3],
        m1[4] * m2[0] + m1[5] * m2[2] + m2[4],
        m1[4] * m2[1] + m1[5] * m2[3] + m2[5],
    ]
}

fn parse_pdf_matrix(obj: Option<&PdfObj>) -> [f64; 6] {
    let Some(arr) = obj.and_then(PdfObj::as_array) else {
        return IDENTITY_MATRIX;
    };
    if arr.len() < 6 {
        return IDENTITY_MATRIX;
    }
    let mut m = IDENTITY_MATRIX;
    for (i, item) in arr.iter().take(6).enumerate() {
        let Some(v) = item.as_f64() else {
            return IDENTITY_MATRIX;
        };
        if !v.is_finite() {
            return IDENTITY_MATRIX;
        }
        m[i] = v;
    }
    m
}

fn text_baseline(trm: [f64; 6]) -> Option<(f64, f64, f64)> {
    let len = trm[0].hypot(trm[1]);
    if !len.is_finite() || len <= 1e-6 {
        return None;
    }
    let ux = trm[0] / len;
    let uy = trm[1] / len;
    let coord = -uy * trm[4] + ux * trm[5];
    coord.is_finite().then_some((ux, uy, coord))
}

fn is_same_baseline(a: (f64, f64, f64), b: (f64, f64, f64)) -> bool {
    let dot = a.0 * b.0 + a.1 * b.1;
    dot > 0.999 && (a.2 - b.2).abs() <= 1.5
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtractedPage {
    pub page_num: usize,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PdfExtractResult {
    pub text: String,
    pub pages: Vec<ExtractedPage>,
    pub pages_extracted: usize,
    pub total_pages: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    pub supported: bool,
}

impl PdfExtractResult {
    fn unsupported(total_pages: usize) -> Self {
        Self {
            text: String::new(),
            pages: Vec::new(),
            pages_extracted: 0,
            total_pages,
            title: None,
            author: None,
            supported: false,
        }
    }
}

#[derive(Debug, Clone)]
enum PdfObj {
    Null,
    Bool,
    Int(i64),
    Real(f64),
    Name(Vec<u8>),
    Str(Vec<u8>),
    Array(Vec<PdfObj>),
    Dict(BTreeMap<Vec<u8>, PdfObj>),
    Ref(u32, u16),
    Stream {
        dict: BTreeMap<Vec<u8>, PdfObj>,
        data_start: usize,
        data_end: usize,
    },
}

impl PdfObj {
    fn as_int(&self) -> Option<i64> {
        match self {
            PdfObj::Int(n) => Some(*n),
            PdfObj::Real(f) if f.is_finite() => Some(*f as i64),
            _ => None,
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match self {
            PdfObj::Int(n) => Some(*n as f64),
            PdfObj::Real(f) => Some(*f),
            _ => None,
        }
    }

    fn as_name(&self) -> Option<&[u8]> {
        match self {
            PdfObj::Name(n) => Some(n.as_slice()),
            _ => None,
        }
    }

    fn as_str_bytes(&self) -> Option<&[u8]> {
        match self {
            PdfObj::Str(b) => Some(b.as_slice()),
            _ => None,
        }
    }

    fn as_array(&self) -> Option<&[PdfObj]> {
        match self {
            PdfObj::Array(a) => Some(a.as_slice()),
            _ => None,
        }
    }

    fn as_dict(&self) -> Option<&BTreeMap<Vec<u8>, PdfObj>> {
        match self {
            PdfObj::Dict(d) => Some(d),
            PdfObj::Stream { dict, .. } => Some(dict),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum XrefLoc {
    Direct(usize),
    Compressed { objstm: u32 },
}

struct BoundedCache<K, V> {
    entries: HashMap<K, (V, usize)>,
    order: VecDeque<K>,
    total_weight: usize,
    max_entries: usize,
    max_weight: usize,
}

impl<K: Eq + std::hash::Hash + Clone, V: Clone> BoundedCache<K, V> {
    fn new(max_entries: usize, max_weight: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            total_weight: 0,
            max_entries,
            max_weight,
        }
    }

    fn get(&mut self, key: &K) -> Option<V> {
        let val = self.entries.get(key)?.0.clone();
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
            self.order.push_back(key.clone());
        }
        Some(val)
    }

    fn insert(&mut self, key: K, val: V, weight: usize) {
        if weight > self.max_weight || self.max_entries == 0 {
            return;
        }
        if let Some((_, old_weight)) = self.entries.remove(&key) {
            self.total_weight = self.total_weight.saturating_sub(old_weight);
            if let Some(pos) = self.order.iter().position(|k| k == &key) {
                self.order.remove(pos);
            }
        }
        while self.entries.len() >= self.max_entries
            || (self.total_weight.saturating_add(weight) > self.max_weight
                && !self.entries.is_empty())
        {
            let Some(evicted) = self.order.pop_front() else {
                break;
            };
            if let Some((_, old_weight)) = self.entries.remove(&evicted) {
                self.total_weight = self.total_weight.saturating_sub(old_weight);
            }
        }
        self.total_weight = self.total_weight.saturating_add(weight);
        self.order.push_back(key.clone());
        self.entries.insert(key, (val, weight));
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

struct PdfDoc<'a> {
    data: &'a [u8],
    base_offset: usize,
    xref: HashMap<u32, XrefLoc>,
    trailer: BTreeMap<Vec<u8>, PdfObj>,
    objstm_cache: HashMap<u32, HashMap<u32, PdfObj>>,
    font_cache: BoundedCache<u32, Arc<FontInfo>>,
    tounicode_cache: BoundedCache<u32, Arc<ToUnicodeCMap>>,
    active_objects: Vec<u32>,
    total_decompressed: usize,
    total_content_bytes: usize,
    total_cmap_bytes: usize,
    form_invocations: usize,
    content_ops: usize,
    saw_actual_text_replacement: bool,
    saw_unsupported_filter: bool,
    saw_stream_error: bool,
}

impl<'a> PdfDoc<'a> {
    fn new(data: &'a [u8], base_offset: usize) -> Self {
        Self {
            data,
            base_offset,
            xref: HashMap::new(),
            trailer: BTreeMap::new(),
            objstm_cache: HashMap::new(),
            font_cache: BoundedCache::new(MAX_FONT_CACHE_ENTRIES, MAX_CMAP_CACHE_BYTES),
            tounicode_cache: BoundedCache::new(
                MAX_TOUNICODE_CACHE_ENTRIES,
                MAX_CMAP_CACHE_BYTES,
            ),
            active_objects: Vec::new(),
            total_decompressed: 0,
            total_content_bytes: 0,
            total_cmap_bytes: 0,
            form_invocations: 0,
            content_ops: 0,
            saw_actual_text_replacement: false,
            saw_unsupported_filter: false,
            saw_stream_error: false,
        }
    }
}

pub fn extract_pdf(bytes: &[u8], max_pages: usize) -> PdfExtractResult {
    let max_pages = max_pages.max(1);
    let Some(base_offset) = find_pdf_header(bytes) else {
        return PdfExtractResult::unsupported(0);
    };

    let mut doc = PdfDoc::new(bytes, base_offset);

    doc.load_xref_and_trailer();

    // Encrypted PDFs are not supported in pure-Rust tier -> fall back to unpdf.
    if let Some(enc) = doc.trailer.get(b"Encrypt".as_slice()) {
        if !matches!(enc, PdfObj::Null) {
            return PdfExtractResult::unsupported(0);
        }
    }

    let (title, author) = doc.extract_metadata();

    let Some(root_ref) = doc.trailer.get(b"Root".as_slice()).cloned() else {
        return PdfExtractResult::unsupported(0);
    };
    let Some(root_obj) = doc.resolve(&root_ref, 0) else {
        return PdfExtractResult::unsupported(0);
    };
    let Some(pages_ref) = root_obj
        .as_dict()
        .and_then(|d| d.get(b"Pages".as_slice()))
        .cloned()
    else {
        return PdfExtractResult::unsupported(0);
    };

    let mut page_nodes: Vec<(PdfObj, Option<PdfObj>)> = Vec::new();
    let mut visited = HashSet::new();
    doc.collect_pages(&pages_ref, None, &mut page_nodes, &mut visited, 0);

    let total_pages = page_nodes.len();
    if total_pages == 0 || doc.saw_unsupported_filter || doc.saw_stream_error {
        return PdfExtractResult::unsupported(total_pages);
    }

    let pages_to_extract = total_pages.min(max_pages);
    let mut extracted_pages = Vec::new();
    let mut had_any_content_stream = false;

    for (idx, (page_obj, inherited_resources)) in page_nodes.into_iter().take(pages_to_extract).enumerate() {
        let page_num = idx + 1;
        let Some(page_dict) = page_obj.as_dict().cloned() else {
            continue;
        };

        let resources = page_dict
            .get(b"Resources".as_slice())
            .cloned()
            .and_then(|r| doc.resolve(&r, 0))
            .or(inherited_resources);

        let fonts = doc.load_resource_subdict(resources.as_ref(), b"Font", false);
        let xobjects = doc.load_resource_subdict(resources.as_ref(), b"XObject", false);
        let properties = doc.load_resource_subdict(resources.as_ref(), b"Properties", true);
        let extgstates = doc.load_resource_subdict(resources.as_ref(), b"ExtGState", false);

        let Some(contents_obj) = page_dict.get(b"Contents".as_slice()).cloned() else {
            continue;
        };
        let stream_bytes = doc.collect_content_streams(&contents_obj);
        if doc.saw_unsupported_filter || doc.saw_stream_error {
            break;
        }
        if !stream_bytes.is_empty() {
            had_any_content_stream = true;
            let font_scope = ScopeMap::root(&fonts);
            let xobject_scope = ScopeMap::root(&xobjects);
            let prop_scope = ScopeMap::root(&properties);
            let gs_scope = ScopeMap::root(&extgstates);
            let mut active_forms = Vec::new();
            let raw_text = doc.interpret_content_stream(
                &stream_bytes,
                &font_scope,
                &xobject_scope,
                &prop_scope,
                &gs_scope,
                0,
                None,
                IDENTITY_MATRIX,
                &mut active_forms,
            );
            if doc.saw_unsupported_filter || doc.saw_stream_error {
                break;
            }
            let normalized = collapse_page_text(&raw_text);
            if !normalized.is_empty() {
                extracted_pages.push(ExtractedPage {
                    page_num,
                    text: normalized,
                });
            }
        }
    }

    if doc.saw_unsupported_filter
        || doc.saw_stream_error
        || (extracted_pages.is_empty() && !doc.saw_actual_text_replacement)
    {
        // Unsupported filter, undecodable stream, or scanned PDF -> let TS fall back to unpdf.
        let _ = had_any_content_stream;
        return PdfExtractResult::unsupported(total_pages);
    }

    let mut body_lines = Vec::new();
    for (i, page) in extracted_pages.iter().enumerate() {
        if i > 0 {
            body_lines.push(String::new());
            body_lines.push(format!("<!-- Page {} -->", page.page_num));
            body_lines.push(String::new());
        }
        body_lines.push(page.text.clone());
    }
    let text = body_lines.join("\n");

    if !text.is_empty() && !looks_readable_text(&text) {
        return PdfExtractResult::unsupported(total_pages);
    }

    PdfExtractResult {
        text,
        pages: extracted_pages,
        pages_extracted: pages_to_extract,
        total_pages,
        title,
        author,
        supported: true,
    }
}

fn find_pdf_header(bytes: &[u8]) -> Option<usize> {
    let limit = bytes.len().min(1024);
    for i in 0..limit.saturating_sub(4) {
        if &bytes[i..i + 5] == b"%PDF-" {
            return Some(i);
        }
    }
    None
}

fn looks_readable_text(text: &str) -> bool {
    let mut non_ws = 0usize;
    let mut suspicious = 0usize;
    for ch in text.chars() {
        if ch.is_whitespace() {
            continue;
        }
        non_ws += 1;
        let code = ch as u32;
        if ch == '\u{FFFD}' || (code < 0x20) || (0xE000..=0xF8FF).contains(&code) {
            suspicious += 1;
        }
    }
    if non_ws == 0 {
        return false;
    }
    (suspicious as f64 / non_ws as f64) <= 0.30
}

fn collapse_page_text(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

impl<'a> PdfDoc<'a> {
    fn load_xref_and_trailer(&mut self) {
        if let Some(startxref) = find_last_startxref(self.data) {
            let mut visited_offsets = HashSet::new();
            let mut next_offset = Some(startxref);
            let mut hops = 0;
            while let Some(rel_offset) = next_offset {
                hops += 1;
                if hops > 32 || !visited_offsets.insert(rel_offset) {
                    break;
                }
                let abs_offset = self.base_offset.saturating_add(rel_offset);
                if abs_offset >= self.data.len() {
                    break;
                }
                next_offset = self.parse_xref_at(abs_offset);
            }
        }

        if self.xref.is_empty() || self.trailer.is_empty() {
            self.fallback_linear_scan();
        }
    }

    fn parse_xref_at(&mut self, offset: usize) -> Option<usize> {
        let mut p = Parser::new(self.data, offset);
        p.skip_ws_and_comments();

        if p.starts_with(b"xref") {
            p.pos += 4;
            loop {
                p.skip_ws_and_comments();
                if p.starts_with(b"trailer") {
                    p.pos += 7;
                    p.skip_ws_and_comments();
                    if let Some(PdfObj::Dict(dict)) = p.parse_obj(0) {
                        let prev = dict
                            .get(b"Prev".as_slice())
                            .and_then(PdfObj::as_int)
                            .and_then(|v| usize::try_from(v).ok());
                        let xref_stm = dict
                            .get(b"XRefStm".as_slice())
                            .and_then(PdfObj::as_int)
                            .and_then(|v| usize::try_from(v).ok());
                        for (k, v) in dict {
                            self.trailer.entry(k).or_insert(v);
                        }
                        if let Some(stm_off) = xref_stm {
                            let abs = self.base_offset.saturating_add(stm_off);
                            if abs < self.data.len() {
                                let _ = self.parse_xref_stream_at(abs);
                            }
                        }
                        return prev;
                    }
                    return None;
                }
                let Some(start_num) = p.parse_uint() else {
                    break;
                };
                let Some(count) = p.parse_uint() else {
                    break;
                };
                let count = count.min(500_000);
                for idx in 0..count {
                    let Some(obj_off) = p.parse_uint() else {
                        break;
                    };
                    let Some(_gen_num) = p.parse_uint() else {
                        break;
                    };
                    p.skip_ws_and_comments();
                    let kind = p.peek().copied();
                    if kind.is_some() {
                        p.pos += 1;
                    }
                    if kind == Some(b'n') {
                        if let (Ok(num), Ok(off)) =
                            (u32::try_from(start_num + idx), usize::try_from(obj_off))
                        {
                            self.xref
                                .entry(num)
                                .or_insert(XrefLoc::Direct(self.base_offset.saturating_add(off)));
                        }
                    }
                }
            }
            None
        } else {
            self.parse_xref_stream_at(offset)
        }
    }

    fn parse_xref_stream_at(&mut self, offset: usize) -> Option<usize> {
        let obj = self.parse_indirect_object_at(offset, 0)?;
        let (dict, data_start, data_end) = match obj {
            PdfObj::Stream {
                dict,
                data_start,
                data_end,
            } => (dict, data_start, data_end),
            _ => return None,
        };

        if dict.get(b"Type".as_slice()).and_then(PdfObj::as_name) != Some(b"XRef") {
            return None;
        }

        let prev = dict
            .get(b"Prev".as_slice())
            .and_then(PdfObj::as_int)
            .and_then(|v| usize::try_from(v).ok());

        for (k, v) in &dict {
            self.trailer.entry(k.clone()).or_insert_with(|| v.clone());
        }

        let w_arr = dict.get(b"W".as_slice())?.as_array()?;
        if w_arr.len() != 3 {
            return prev;
        }
        let w0 = usize::try_from(w_arr[0].as_int()?).ok()?;
        let w1 = usize::try_from(w_arr[1].as_int()?).ok()?;
        let w2 = usize::try_from(w_arr[2].as_int()?).ok()?;
        let entry_size = w0.checked_add(w1)?.checked_add(w2)?;
        if entry_size == 0 || w0 > 8 || w1 > 8 || w2 > 8 {
            return prev;
        }

        let size = dict
            .get(b"Size".as_slice())
            .and_then(PdfObj::as_int)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(0);

        let index_pairs: Vec<(usize, usize)> = if let Some(idx_arr) =
            dict.get(b"Index".as_slice()).and_then(PdfObj::as_array)
        {
            let mut pairs = Vec::new();
            for chunk in idx_arr.chunks_exact(2) {
                if let (Some(s), Some(c)) = (chunk[0].as_int(), chunk[1].as_int()) {
                    if s >= 0 && c >= 0 {
                        pairs.push((s as usize, c as usize));
                    }
                }
            }
            pairs
        } else {
            vec![(0, size)]
        };

        let Some(decoded) = self.decode_stream_bytes(&dict, data_start, data_end, 0) else {
            return prev;
        };

        let mut cursor = 0usize;
        for (start, count) in index_pairs {
            for i in 0..count {
                if cursor + entry_size > decoded.len() {
                    break;
                }
                let f0 = if w0 == 0 {
                    1u64
                } else {
                    read_be_uint(&decoded[cursor..cursor + w0])
                };
                let f1 = read_be_uint(&decoded[cursor + w0..cursor + w0 + w1]);
                let f2 = read_be_uint(&decoded[cursor + w0 + w1..cursor + entry_size]);
                cursor += entry_size;

                let Ok(obj_num) = u32::try_from(start + i) else {
                    continue;
                };
                match f0 {
                    1 => {
                        if let Ok(off) = usize::try_from(f1) {
                            self.xref
                                .entry(obj_num)
                                .or_insert(XrefLoc::Direct(self.base_offset.saturating_add(off)));
                        }
                    }
                    2 => {
                        let _ = f2;
                        if let Ok(objstm) = u32::try_from(f1) {
                            self.xref
                                .entry(obj_num)
                                .or_insert(XrefLoc::Compressed { objstm });
                        }
                    }
                    _ => {}
                }
            }
        }

        prev
    }

    fn fallback_linear_scan(&mut self) {
        let bytes = self.data;
        let len = bytes.len();
        let mut i = self.base_offset;
        while i < len {
            let line_start = i;
            if bytes[i].is_ascii_digit() {
                let mut p = Parser::new(bytes, i);
                if let (Some(obj_num), Some(_gen_num)) = (p.parse_uint(), p.parse_uint()) {
                    p.skip_ws_and_comments();
                    if p.starts_with(b"obj")
                        && p.pos + 3 < len
                        && (bytes[p.pos + 3].is_ascii_whitespace()
                            || bytes[p.pos + 3] == b'<'
                            || bytes[p.pos + 3] == b'[')
                    {
                        if let Ok(num) = u32::try_from(obj_num) {
                            self.xref
                                .entry(num)
                                .or_insert(XrefLoc::Direct(line_start));
                        }
                    }
                }
            }
            if bytes[i..].starts_with(b"trailer")
                && (i == 0 || bytes[i - 1].is_ascii_whitespace())
            {
                let mut p = Parser::new(bytes, i + 7);
                p.skip_ws_and_comments();
                if let Some(PdfObj::Dict(dict)) = p.parse_obj(0) {
                    for (k, v) in dict {
                        self.trailer.insert(k, v);
                    }
                }
            }
            while i < len && bytes[i] != b'\n' && bytes[i] != b'\r' {
                i += 1;
            }
            while i < len && (bytes[i] == b'\n' || bytes[i] == b'\r') {
                i += 1;
            }
        }
    }

    fn resolve(&mut self, obj: &PdfObj, depth: usize) -> Option<PdfObj> {
        if depth >= MAX_RECURSION {
            self.saw_stream_error = true;
            return None;
        }
        match obj {
            PdfObj::Ref(num, _gen) => {
                let fetched = self.get_object(*num, depth + 1)?;
                self.resolve(&fetched, depth + 1)
            }
            other => Some(other.clone()),
        }
    }

    fn get_object(&mut self, obj_num: u32, depth: usize) -> Option<PdfObj> {
        if depth >= MAX_RECURSION || self.active_objects.contains(&obj_num) {
            self.saw_stream_error = true;
            return None;
        }
        let loc = *self.xref.get(&obj_num)?;
        self.active_objects.push(obj_num);
        let result = match loc {
            XrefLoc::Direct(offset) => self.parse_indirect_object_at(offset, depth + 1),
            XrefLoc::Compressed { objstm } => {
                if !self.objstm_cache.contains_key(&objstm) {
                    let parsed = self.load_objstm(objstm, depth + 1).unwrap_or_default();
                    self.objstm_cache.insert(objstm, parsed);
                }
                self.objstm_cache
                    .get(&objstm)
                    .and_then(|m| m.get(&obj_num))
                    .cloned()
            }
        };
        self.active_objects.pop();
        result
    }

    fn load_objstm(&mut self, objstm_num: u32, depth: usize) -> Option<HashMap<u32, PdfObj>> {
        if depth >= MAX_RECURSION || self.active_objects.contains(&objstm_num) {
            self.saw_stream_error = true;
            return None;
        }
        let obj = self.get_object(objstm_num, depth + 1)?;
        let (dict, data_start, data_end) = match obj {
            PdfObj::Stream {
                dict,
                data_start,
                data_end,
            } => (dict, data_start, data_end),
            _ => return None,
        };
        let n = usize::try_from(dict.get(b"N".as_slice())?.as_int()?).ok()?;
        let first = usize::try_from(dict.get(b"First".as_slice())?.as_int()?).ok()?;
        self.active_objects.push(objstm_num);
        let decoded = self.decode_stream_bytes(&dict, data_start, data_end, depth + 1);
        self.active_objects.pop();
        let decoded = decoded?;
        if first > decoded.len() {
            return None;
        }

        let mut header_parser = Parser::new(&decoded[..first], 0);
        let mut pairs = Vec::with_capacity(n.min(10_000));
        for _ in 0..n.min(50_000) {
            let Some(num) = header_parser.parse_uint() else {
                break;
            };
            let Some(rel_off) = header_parser.parse_uint() else {
                break;
            };
            if let (Ok(num32), Ok(off)) = (u32::try_from(num), usize::try_from(rel_off)) {
                pairs.push((num32, off));
            }
        }

        let mut map = HashMap::with_capacity(pairs.len());
        for (num32, rel_off) in pairs {
            let start = first.saturating_add(rel_off);
            if start < decoded.len() {
                let mut p = Parser::new(&decoded, start);
                if let Some(val) = p.parse_obj(0) {
                    map.insert(num32, val);
                }
            }
        }
        Some(map)
    }

    fn parse_indirect_object_at(&mut self, offset: usize, depth: usize) -> Option<PdfObj> {
        if depth >= MAX_RECURSION {
            self.saw_stream_error = true;
            return None;
        }
        if offset >= self.data.len() {
            return None;
        }
        let mut p = Parser::new(self.data, offset);
        let _num = p.parse_uint()?;
        let _gen = p.parse_uint()?;
        p.skip_ws_and_comments();
        if !p.starts_with(b"obj") {
            return None;
        }
        p.pos += 3;
        let obj = p.parse_obj(0)?;
        if let PdfObj::Dict(dict) = obj {
            p.skip_ws_and_comments();
            if p.starts_with(b"stream") {
                p.pos += 6;
                // PDF spec: stream keyword must be followed by \r\n or \n
                if p.pos + 1 < self.data.len()
                    && self.data[p.pos] == b'\r'
                    && self.data[p.pos + 1] == b'\n'
                {
                    p.pos += 2;
                } else if p.pos < self.data.len() && self.data[p.pos] == b'\n' {
                    p.pos += 1;
                } else if p.pos < self.data.len() && self.data[p.pos] == b'\r' {
                    p.pos += 1;
                }
                let data_start = p.pos;
                let declared_len = dict
                    .get(b"Length".as_slice())
                    .cloned()
                    .and_then(|v| match v {
                        PdfObj::Int(n) => usize::try_from(n).ok(),
                        PdfObj::Ref(_, _) => self
                            .resolve(&v, depth + 1)
                            .and_then(|o| o.as_int())
                            .and_then(|n| usize::try_from(n).ok()),
                        _ => None,
                    });

                let data_end = if let Some(dlen) = declared_len {
                    let cand = data_start.saturating_add(dlen);
                    if cand <= self.data.len() && has_endstream_near(self.data, cand) {
                        cand
                    } else {
                        find_endstream(self.data, data_start).unwrap_or(cand.min(self.data.len()))
                    }
                } else {
                    find_endstream(self.data, data_start).unwrap_or(self.data.len())
                };

                return Some(PdfObj::Stream {
                    dict,
                    data_start,
                    data_end: data_end.max(data_start),
                });
            }
            return Some(PdfObj::Dict(dict));
        }
        Some(obj)
    }

    fn decode_stream_bytes(
        &mut self,
        dict: &BTreeMap<Vec<u8>, PdfObj>,
        data_start: usize,
        data_end: usize,
        depth: usize,
    ) -> Option<Vec<u8>> {
        self.decode_stream_bytes_capped(
            dict,
            data_start,
            data_end,
            depth,
            MAX_STREAM_DECOMPRESSED_BYTES,
        )
    }

    fn decode_stream_bytes_capped(
        &mut self,
        dict: &BTreeMap<Vec<u8>, PdfObj>,
        data_start: usize,
        data_end: usize,
        depth: usize,
        max_out_bytes: usize,
    ) -> Option<Vec<u8>> {
        if depth >= MAX_RECURSION {
            self.saw_stream_error = true;
            return None;
        }
        if data_start > data_end || data_end > self.data.len() {
            return None;
        }
        let max_out_bytes = max_out_bytes.min(MAX_STREAM_DECOMPRESSED_BYTES);
        if data_end - data_start > MAX_STREAM_DECOMPRESSED_BYTES {
            return None;
        }

        let filters: Vec<Vec<u8>> = match dict.get(b"Filter".as_slice()).cloned() {
            None => Vec::new(),
            Some(f) => {
                let resolved = self.resolve(&f, depth + 1)?;
                match resolved {
                    PdfObj::Name(n) => vec![n],
                    PdfObj::Array(arr) => arr
                        .into_iter()
                        .filter_map(|item| self.resolve(&item, depth + 1))
                        .filter_map(|o| o.as_name().map(|s| s.to_vec()))
                        .collect(),
                    _ => Vec::new(),
                }
            }
        };

        if filters.is_empty() && data_end - data_start > max_out_bytes {
            return None;
        }
        let mut current = self.data[data_start..data_end].to_vec();

        let decode_parms: Vec<Option<BTreeMap<Vec<u8>, PdfObj>>> =
            match dict.get(b"DecodeParms".as_slice()).cloned() {
                None => Vec::new(),
                Some(dp) => match self.resolve(&dp, depth + 1) {
                    Some(PdfObj::Dict(d)) => vec![Some(d)],
                    Some(PdfObj::Array(arr)) => arr
                        .into_iter()
                        .map(|item| {
                            self.resolve(&item, depth + 1)
                                .and_then(|o| o.as_dict().cloned())
                        })
                        .collect(),
                    _ => Vec::new(),
                },
            };

        for (idx, filter) in filters.iter().enumerate() {
            let parms = decode_parms.get(idx).and_then(|p| p.as_ref());
            match filter.as_slice() {
                b"FlateDecode" | b"Fl" => {
                    let remaining = MAX_TOTAL_DECOMPRESSED_BYTES
                        .saturating_sub(self.total_decompressed)
                        .min(max_out_bytes);
                    let mut out = decompress_flate(&current, remaining)?;
                    self.total_decompressed = self.total_decompressed.saturating_add(out.len());
                    if let Some(pdict) = parms {
                        out = apply_predictor(&out, pdict)?;
                    }
                    current = out;
                }
                b"ASCIIHexDecode" | b"AHx" => {
                    current = decode_ascii_hex(&current);
                }
                b"ASCII85Decode" | b"A85" => {
                    current = decode_ascii85(&current)?;
                }
                _ => {
                    self.saw_unsupported_filter = true;
                    return None;
                }
            }
        }

        if current.len() > max_out_bytes {
            return None;
        }

        Some(current)
    }

    fn extract_metadata(&mut self) -> (Option<String>, Option<String>) {
        let Some(info_ref) = self.trailer.get(b"Info".as_slice()).cloned() else {
            return (None, None);
        };
        let Some(info_obj) = self.resolve(&info_ref, 0) else {
            return (None, None);
        };
        let Some(dict) = info_obj.as_dict() else {
            return (None, None);
        };
        let title = dict
            .get(b"Title".as_slice())
            .and_then(PdfObj::as_str_bytes)
            .map(decode_pdf_text_string)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let author = dict
            .get(b"Author".as_slice())
            .and_then(PdfObj::as_str_bytes)
            .map(decode_pdf_text_string)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        (title, author)
    }

    fn collect_pages(
        &mut self,
        node_ref: &PdfObj,
        inherited_resources: Option<PdfObj>,
        out: &mut Vec<(PdfObj, Option<PdfObj>)>,
        visited: &mut HashSet<u32>,
        depth: usize,
    ) {
        if depth >= MAX_RECURSION {
            self.saw_stream_error = true;
            return;
        }
        if let PdfObj::Ref(num, _) = node_ref {
            if !visited.insert(*num) {
                self.saw_stream_error = true;
                return;
            }
        }
        let Some(node) = self.resolve(node_ref, 0) else {
            self.saw_stream_error = true;
            return;
        };
        let Some(dict) = node.as_dict().cloned() else {
            self.saw_stream_error = true;
            return;
        };
        let node_resources = dict
            .get(b"Resources".as_slice())
            .cloned()
            .and_then(|r| self.resolve(&r, 0))
            .or(inherited_resources);

        match dict.get(b"Type".as_slice()).and_then(PdfObj::as_name) {
            Some(b"Page") => {
                out.push((node, node_resources));
            }
            Some(b"Pages") => {
                if let Some(kids_obj) = dict.get(b"Kids".as_slice()).cloned() {
                    if let Some(PdfObj::Array(kids)) = self.resolve(&kids_obj, 0) {
                        for kid in kids {
                            self.collect_pages(&kid, node_resources.clone(), out, visited, depth + 1);
                            if self.saw_stream_error || self.saw_unsupported_filter {
                                return;
                            }
                        }
                    } else {
                        self.saw_stream_error = true;
                    }
                }
            }
            _ => {
                if let Some(kids_obj) = dict.get(b"Kids".as_slice()).cloned() {
                    if let Some(PdfObj::Array(kids)) = self.resolve(&kids_obj, 0) {
                        for kid in kids {
                            self.collect_pages(&kid, node_resources.clone(), out, visited, depth + 1);
                            if self.saw_stream_error || self.saw_unsupported_filter {
                                return;
                            }
                        }
                    } else {
                        self.saw_stream_error = true;
                    }
                } else if dict.contains_key(b"Contents".as_slice()) {
                    out.push((node, node_resources));
                }
            }
        }
    }

    fn charge_content_bytes(&mut self, bytes: usize) -> bool {
        if self.total_content_bytes.saturating_add(bytes) > MAX_CONTENT_BYTES {
            self.saw_stream_error = true;
            return false;
        }
        self.total_content_bytes += bytes;
        true
    }

    fn collect_content_streams(&mut self, contents_obj: &PdfObj) -> Vec<u8> {
        let Some(resolved) = self.resolve(contents_obj, 0) else {
            self.saw_stream_error = true;
            return Vec::new();
        };
        match resolved {
            PdfObj::Stream {
                dict,
                data_start,
                data_end,
            } => {
                if dict.get(b"Filter".as_slice()).is_none()
                    && self
                        .total_content_bytes
                        .saturating_add(data_end.saturating_sub(data_start))
                        > MAX_CONTENT_BYTES
                {
                    self.saw_stream_error = true;
                    return Vec::new();
                }
                match self.decode_stream_bytes(&dict, data_start, data_end, 0) {
                    Some(decoded) if self.charge_content_bytes(decoded.len()) => decoded,
                    _ => {
                        self.saw_stream_error = true;
                        Vec::new()
                    }
                }
            }
            PdfObj::Array(items) => {
                let mut combined = Vec::new();
                for item in items {
                    if self.saw_stream_error || self.saw_unsupported_filter {
                        return Vec::new();
                    }
                    if let Some(PdfObj::Stream {
                        dict,
                        data_start,
                        data_end,
                    }) = self.resolve(&item, 0)
                    {
                        let sep = usize::from(!combined.is_empty());
                        if dict.get(b"Filter".as_slice()).is_none()
                            && self
                                .total_content_bytes
                                .saturating_add(data_end.saturating_sub(data_start))
                                .saturating_add(sep)
                                > MAX_CONTENT_BYTES
                        {
                            self.saw_stream_error = true;
                            return Vec::new();
                        }
                        if let Some(decoded) =
                            self.decode_stream_bytes(&dict, data_start, data_end, 0)
                        {
                            if !self.charge_content_bytes(decoded.len().saturating_add(sep)) {
                                return Vec::new();
                            }
                            if sep > 0 {
                                combined.push(b'\n');
                            }
                            combined.extend_from_slice(&decoded);
                        } else {
                            self.saw_stream_error = true;
                            return Vec::new();
                        }
                    } else {
                        self.saw_stream_error = true;
                        return Vec::new();
                    }
                }
                combined
            }
            PdfObj::Null => Vec::new(),
            _ => {
                self.saw_stream_error = true;
                Vec::new()
            }
        }
    }

    fn load_resource_subdict(
        &mut self,
        resources: Option<&PdfObj>,
        key: &[u8],
        error_on_unresolved: bool,
    ) -> HashMap<Vec<u8>, PdfObj> {
        let mut out = HashMap::new();
        let Some(res_dict) = resources.and_then(PdfObj::as_dict) else {
            return out;
        };
        let Some(entry) = res_dict.get(key).cloned() else {
            return out;
        };
        let Some(obj) = self.resolve(&entry, 0) else {
            if error_on_unresolved {
                self.saw_stream_error = true;
            }
            return out;
        };
        let Some(dict) = obj.as_dict().cloned() else {
            return out;
        };
        for (name, val) in dict {
            out.insert(name, val);
        }
        out
    }

    fn resolve_font_ref(&mut self, font_ref: &PdfObj) -> Option<Arc<FontInfo>> {
        if let PdfObj::Ref(num, _) = font_ref {
            if let Some(cached) = self.font_cache.get(num) {
                return Some(cached);
            }
            let font_obj = self.resolve(font_ref, 0)?;
            let fdict = font_obj.as_dict()?.clone();
            let info = Arc::new(self.parse_font_info(&fdict));
            let weight = info.cache_weight();
            self.font_cache.insert(*num, Arc::clone(&info), weight);
            return Some(info);
        }
        let fdict = font_ref.as_dict()?.clone();
        Some(Arc::new(self.parse_font_info(&fdict)))
    }

    fn parse_font_info(&mut self, fdict: &BTreeMap<Vec<u8>, PdfObj>) -> FontInfo {
        let mut info = FontInfo::default();

        // 1. ToUnicode CMap
        if let Some(tu_ref) = fdict.get(b"ToUnicode".as_slice()).cloned() {
            let cached = match &tu_ref {
                PdfObj::Ref(num, _) => self.tounicode_cache.get(num),
                _ => None,
            };
            if let Some(cmap) = cached {
                info.to_unicode = Some(cmap);
            } else if let Some(PdfObj::Stream {
                dict,
                data_start,
                data_end,
            }) = self.resolve(&tu_ref, 0)
            {
                if let Some(cmap_bytes) = self.decode_stream_bytes_capped(
                    &dict,
                    data_start,
                    data_end,
                    0,
                    MAX_CMAP_STREAM_BYTES,
                ) {
                    let remaining =
                        MAX_TOTAL_CMAP_EXPANDED_BYTES.saturating_sub(self.total_cmap_bytes);
                    if let Some(cmap) = parse_tounicode_cmap(&cmap_bytes, remaining) {
                        self.total_cmap_bytes =
                            self.total_cmap_bytes.saturating_add(cmap.expanded_bytes);
                        let weight = cmap.expanded_bytes.max(1);
                        let cmap = Arc::new(cmap);
                        if let PdfObj::Ref(num, _) = tu_ref {
                            self.tounicode_cache.insert(num, Arc::clone(&cmap), weight);
                        }
                        info.to_unicode = Some(cmap);
                    } else {
                        self.saw_stream_error = true;
                    }
                } else {
                    self.saw_stream_error = true;
                }
            }
        }

        // 2. Encoding / Differences
        let base_font = fdict.get(b"BaseFont".as_slice()).and_then(PdfObj::as_name);
        let is_standard_latin = base_font.is_some_and(is_standard_latin_font);
        let mut has_known_encoding = false;
        if is_standard_latin {
            info.base_encoding = BaseEncoding::Standard;
            has_known_encoding = true;
        }
        if let Some(enc_ref) = fdict.get(b"Encoding".as_slice()).cloned() {
            if let Some(enc_obj) = self.resolve(&enc_ref, 0) {
                match enc_obj {
                    PdfObj::Name(name) => {
                        if let Some(enc) = BaseEncoding::from_name(&name) {
                            info.base_encoding = enc;
                            has_known_encoding = true;
                        } else {
                            has_known_encoding = false;
                        }
                    }
                    PdfObj::Dict(edict) => {
                        if let Some(base_name) =
                            edict.get(b"BaseEncoding".as_slice()).and_then(PdfObj::as_name)
                        {
                            if let Some(enc) = BaseEncoding::from_name(base_name) {
                                info.base_encoding = enc;
                                has_known_encoding = true;
                            } else {
                                has_known_encoding = false;
                            }
                        }
                        if let Some(diffs_ref) = edict.get(b"Differences".as_slice()).cloned() {
                            if let Some(PdfObj::Array(diffs)) = self.resolve(&diffs_ref, 0) {
                                let mut code: i64 = 0;
                                for item in diffs {
                                    match item {
                                        PdfObj::Int(n) => code = n,
                                        PdfObj::Name(gname) => {
                                            if (0..=255).contains(&code) {
                                                info.differences.insert(code as u8, glyph_name_to_str(&gname));
                                            }
                                            code += 1;
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }

        if fdict.get(b"Subtype".as_slice()).and_then(PdfObj::as_name) == Some(b"Type0") {
            info.is_type0 = true;
        }
        if info.to_unicode.is_none() && !has_known_encoding {
            info.unsupported_encoding = true;
        }

        info
    }

    fn interpret_content_stream(
        &mut self,
        stream: &[u8],
        fonts: &ScopeMap<'_, PdfObj>,
        xobjects: &ScopeMap<'_, PdfObj>,
        properties: &ScopeMap<'_, PdfObj>,
        extgstates: &ScopeMap<'_, PdfObj>,
        form_depth: usize,
        initial_font: Option<Arc<FontInfo>>,
        initial_ctm: [f64; 6],
        active_forms: &mut Vec<u32>,
    ) -> String {
        let mut out = String::new();
        let mut operands: Vec<PdfObj> = Vec::new();
        let mut current_font: Option<Arc<FontInfo>> = initial_font;
        let mut ctm: [f64; 6] = initial_ctm;
        let mut tlm: [f64; 6] = IDENTITY_MATRIX;
        let mut gstate_stack: Vec<(Option<Arc<FontInfo>>, [f64; 6])> = Vec::new();
        let mut direct_font_cache: HashMap<(usize, Vec<u8>), Arc<FontInfo>> = HashMap::new();
        let mut mc_actual_stack: Vec<bool> = Vec::new();
        let mut actual_text_depth: usize = 0;
        let mut pending_actual_text: Option<String> = None;
        let mut in_text = false;
        let mut cur_pos: (f64, f64) = (0.0, 0.0);
        let mut cur_baseline: Option<(f64, f64, f64)> = None;
        let mut last_emitted_baseline: Option<(f64, f64, f64)> = None;
        let mut line_has_text = false;
        let mut last_text_ended_ws = true;
        let mut pending_same_baseline_reposition = false;

        let mut p = Parser::new(stream, 0);
        while let Some(tok) = p.next_content_token() {
            if self.saw_stream_error || self.saw_unsupported_filter {
                break;
            }
            match tok {
                ContentToken::Obj(obj) => {
                    if operands.len() < 256 {
                        operands.push(obj);
                    }
                }
                ContentToken::Op(op) => {
                    self.content_ops += 1;
                    if self.content_ops > MAX_CONTENT_OPS {
                        self.saw_stream_error = true;
                        break;
                    }
                    match op.as_slice() {
                        b"BI" => {
                            // Inline-image binary payloads can contain arbitrary bytes; fall back to unpdf.
                            self.saw_stream_error = true;
                            break;
                        }
                        b"q" => {
                            if gstate_stack.len() >= 128 {
                                self.saw_stream_error = true;
                                break;
                            }
                            gstate_stack.push((current_font.clone(), ctm));
                        }
                        b"Q" => {
                            if let Some((saved_font, saved_ctm)) = gstate_stack.pop() {
                                current_font = saved_font;
                                ctm = saved_ctm;
                            }
                        }
                        b"cm" => {
                            if operands.len() >= 6 {
                                let m = [
                                    operands[operands.len() - 6].as_f64().unwrap_or(1.0),
                                    operands[operands.len() - 5].as_f64().unwrap_or(0.0),
                                    operands[operands.len() - 4].as_f64().unwrap_or(0.0),
                                    operands[operands.len() - 3].as_f64().unwrap_or(1.0),
                                    operands[operands.len() - 2].as_f64().unwrap_or(0.0),
                                    operands[operands.len() - 1].as_f64().unwrap_or(0.0),
                                ];
                                if m.iter().all(|v| v.is_finite()) {
                                    ctm = mat_mul(m, ctm);
                                }
                            }
                        }
                        b"BT" => {
                            in_text = true;
                            tlm = IDENTITY_MATRIX;
                            let trm = mat_mul(tlm, ctm);
                            cur_pos = (trm[4], trm[5]);
                            cur_baseline = (ctm != IDENTITY_MATRIX)
                                .then(|| text_baseline(trm))
                                .flatten();
                            line_has_text = false;
                            pending_same_baseline_reposition = match (cur_baseline, last_emitted_baseline)
                            {
                                (Some(cur), Some(prev)) => {
                                    !last_text_ended_ws && is_same_baseline(cur, prev)
                                }
                                _ => false,
                            };
                            if (actual_text_depth == 0 || pending_actual_text.is_some())
                                && !out.is_empty()
                                && !out.ends_with(char::is_whitespace)
                            {
                                out.push(' ');
                            }
                        }
                        b"ET" => {
                            in_text = false;
                            line_has_text = false;
                            pending_same_baseline_reposition = false;
                            if actual_text_depth == 0 && !out.is_empty() && !out.ends_with('\n') {
                                out.push('\n');
                            }
                        }
                        b"Tf" => {
                            if operands.len() >= 2 {
                                if let Some(fname) = operands[operands.len() - 2].as_name() {
                                    current_font =
                                        fonts.get_with_scope_id(fname).and_then(|(scope_id, fref)| {
                                            if matches!(fref, PdfObj::Ref(_, _)) {
                                                let cloned = fref.clone();
                                                self.resolve_font_ref(&cloned)
                                            } else {
                                                let key = (scope_id, fname.to_vec());
                                                if let Some(cached) = direct_font_cache.get(&key) {
                                                    return Some(cached.clone());
                                                }
                                                let cloned = fref.clone();
                                                let parsed = self.resolve_font_ref(&cloned)?;
                                                direct_font_cache.insert(key, parsed.clone());
                                                Some(parsed)
                                            }
                                        });
                                }
                            }
                        }
                        b"Td" | b"TD" => {
                            if operands.len() >= 2 {
                                let tx = operands[operands.len() - 2].as_f64().unwrap_or(0.0);
                                let ty = operands[operands.len() - 1].as_f64().unwrap_or(0.0);
                                tlm = mat_mul([1.0, 0.0, 0.0, 1.0, tx, ty], tlm);
                                let trm = mat_mul(tlm, ctm);
                                let next_baseline = text_baseline(trm);
                                let moved_dist =
                                    (trm[4] - cur_pos.0).hypot(trm[5] - cur_pos.1);
                                if actual_text_depth == 0 || pending_actual_text.is_some() {
                                    let same_prev = matches!(
                                        (next_baseline, last_emitted_baseline),
                                        (Some(n), Some(p)) if is_same_baseline(n, p)
                                    );
                                    let moved_off_line = match (next_baseline, cur_baseline) {
                                        (Some(n), Some(c)) => !is_same_baseline(n, c),
                                        _ => ty.abs() > 0.5,
                                    };
                                    if (moved_off_line || ty.abs() > 0.5)
                                        && (!same_prev || last_text_ended_ws)
                                    {
                                        push_break(&mut out, '\n');
                                        line_has_text = false;
                                        pending_same_baseline_reposition = false;
                                    } else if (line_has_text || same_prev)
                                        && !last_text_ended_ws
                                        && (moved_dist > 0.5 || tx.abs() > 0.5 || ty.abs() > 0.5)
                                    {
                                        pending_same_baseline_reposition = true;
                                    }
                                }
                                cur_pos = (trm[4], trm[5]);
                                cur_baseline = next_baseline;
                            }
                        }
                        b"Tm" => {
                            if operands.len() >= 6 {
                                let m = [
                                    operands[operands.len() - 6].as_f64().unwrap_or(1.0),
                                    operands[operands.len() - 5].as_f64().unwrap_or(0.0),
                                    operands[operands.len() - 4].as_f64().unwrap_or(0.0),
                                    operands[operands.len() - 3].as_f64().unwrap_or(1.0),
                                    operands[operands.len() - 2].as_f64().unwrap_or(0.0),
                                    operands[operands.len() - 1].as_f64().unwrap_or(0.0),
                                ];
                                if m.iter().all(|v| v.is_finite()) {
                                    tlm = m;
                                    let trm = mat_mul(tlm, ctm);
                                    let next_baseline = text_baseline(trm);
                                    if actual_text_depth == 0 || pending_actual_text.is_some() {
                                        match (next_baseline, last_emitted_baseline) {
                                            (Some(next), Some(prev)) => {
                                                if !is_same_baseline(next, prev) {
                                                    push_break(&mut out, '\n');
                                                    line_has_text = false;
                                                    pending_same_baseline_reposition = false;
                                                } else if !last_text_ended_ws {
                                                    pending_same_baseline_reposition = true;
                                                }
                                            }
                                            (None, _)
                                                if line_has_text && !last_text_ended_ws =>
                                            {
                                                pending_same_baseline_reposition = true;
                                            }
                                            _ => {}
                                        }
                                    }
                                    cur_pos = (trm[4], trm[5]);
                                    cur_baseline = next_baseline;
                                }
                            }
                        }
                        b"T*" => {
                            cur_baseline = None;
                            last_emitted_baseline = None;
                            line_has_text = false;
                            pending_same_baseline_reposition = false;
                            if actual_text_depth == 0 || pending_actual_text.is_some() {
                                push_break(&mut out, '\n');
                            }
                        }
                        b"Tj" => {
                            if in_text {
                                if let Some(bytes) =
                                    operands.last().and_then(PdfObj::as_str_bytes)
                                {
                                    if actual_text_depth > 0 {
                                        if !bytes.is_empty() {
                                            if let Some(text) = pending_actual_text.take() {
                                                if pending_same_baseline_reposition
                                                    && !text.is_empty()
                                                    && !text.starts_with(char::is_whitespace)
                                                {
                                                    self.saw_stream_error = true;
                                                    break;
                                                }
                                                pending_same_baseline_reposition = false;
                                                out.push_str(&text);
                                                if !text.is_empty() {
                                                    line_has_text = true;
                                                    last_text_ended_ws =
                                                        out.ends_with(char::is_whitespace);
                                                    if cur_baseline.is_some() {
                                                        last_emitted_baseline = cur_baseline;
                                                    }
                                                }
                                            }
                                        }
                                    } else {
                                        let start_len = out.len();
                                        if !decode_font_bytes(
                                            bytes,
                                            current_font.as_deref(),
                                            &mut out,
                                        ) {
                                            self.saw_stream_error = true;
                                        } else if out.len() > start_len {
                                            if pending_same_baseline_reposition
                                                && !out[start_len..]
                                                    .starts_with(char::is_whitespace)
                                            {
                                                self.saw_stream_error = true;
                                                break;
                                            }
                                            pending_same_baseline_reposition = false;
                                            line_has_text = true;
                                            last_text_ended_ws =
                                                out.ends_with(char::is_whitespace);
                                            if cur_baseline.is_some() {
                                                last_emitted_baseline = cur_baseline;
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        b"'" | b"\"" => {
                            if in_text {
                                cur_baseline = None;
                                last_emitted_baseline = None;
                                line_has_text = false;
                                pending_same_baseline_reposition = false;
                                if actual_text_depth > 0 {
                                    if let Some(text) = pending_actual_text.take() {
                                        push_break(&mut out, '\n');
                                        out.push_str(&text);
                                        if !text.is_empty() {
                                            line_has_text = true;
                                            last_text_ended_ws =
                                                out.ends_with(char::is_whitespace);
                                        }
                                    }
                                } else {
                                    push_break(&mut out, '\n');
                                    if let Some(bytes) =
                                        operands.last().and_then(PdfObj::as_str_bytes)
                                    {
                                        let start_len = out.len();
                                        if !decode_font_bytes(
                                            bytes,
                                            current_font.as_deref(),
                                            &mut out,
                                        ) {
                                            self.saw_stream_error = true;
                                        } else if out.len() > start_len {
                                            line_has_text = true;
                                            last_text_ended_ws =
                                                out.ends_with(char::is_whitespace);
                                        }
                                    }
                                }
                            }
                        }
                        b"TJ" => {
                            if in_text {
                                if let Some(arr) = operands.last().and_then(PdfObj::as_array) {
                                    let mut net_adj = 0.0_f64;
                                    if actual_text_depth > 0 {
                                        for item in arr {
                                            if pending_actual_text.is_none() {
                                                break;
                                            }
                                            match item {
                                                PdfObj::Str(bytes) if !bytes.is_empty() => {
                                                    if net_adj < -120.0 {
                                                        push_break(&mut out, ' ');
                                                        pending_same_baseline_reposition = false;
                                                    }
                                                    net_adj = 0.0;
                                                    if let Some(text) = pending_actual_text.take() {
                                                        if pending_same_baseline_reposition
                                                            && !text.is_empty()
                                                            && !text
                                                                .starts_with(char::is_whitespace)
                                                        {
                                                            self.saw_stream_error = true;
                                                            break;
                                                        }
                                                        pending_same_baseline_reposition = false;
                                                        out.push_str(&text);
                                                        if !text.is_empty() {
                                                            line_has_text = true;
                                                            last_text_ended_ws =
                                                                out.ends_with(char::is_whitespace);
                                                            if cur_baseline.is_some() {
                                                                last_emitted_baseline =
                                                                    cur_baseline;
                                                            }
                                                        }
                                                    }
                                                }
                                                PdfObj::Int(n) => net_adj += *n as f64,
                                                PdfObj::Real(f) => net_adj += *f,
                                                _ => {}
                                            }
                                        }
                                        if pending_actual_text.is_some() && net_adj < -120.0 {
                                            push_break(&mut out, ' ');
                                            pending_same_baseline_reposition = false;
                                        }
                                    } else {
                                        for item in arr {
                                            match item {
                                                PdfObj::Str(bytes) if !bytes.is_empty() => {
                                                    if net_adj < -120.0 {
                                                        push_break(&mut out, ' ');
                                                        pending_same_baseline_reposition = false;
                                                    }
                                                    net_adj = 0.0;
                                                    let start_len = out.len();
                                                    if !decode_font_bytes(
                                                        bytes,
                                                        current_font.as_deref(),
                                                        &mut out,
                                                    ) {
                                                        self.saw_stream_error = true;
                                                        break;
                                                    }
                                                    if out.len() > start_len {
                                                        if pending_same_baseline_reposition
                                                            && !out[start_len..]
                                                                .starts_with(char::is_whitespace)
                                                        {
                                                            self.saw_stream_error = true;
                                                            break;
                                                        }
                                                        pending_same_baseline_reposition = false;
                                                        line_has_text = true;
                                                        last_text_ended_ws =
                                                            out.ends_with(char::is_whitespace);
                                                        if cur_baseline.is_some() {
                                                            last_emitted_baseline = cur_baseline;
                                                        }
                                                    }
                                                }
                                                PdfObj::Int(n) => net_adj += *n as f64,
                                                PdfObj::Real(f) => net_adj += *f,
                                                _ => {}
                                            }
                                        }
                                        if net_adj < -120.0 {
                                            push_break(&mut out, ' ');
                                            last_text_ended_ws = true;
                                            pending_same_baseline_reposition = false;
                                        }
                                    }
                                }
                            }
                        }
                        b"Do" => {
                            if actual_text_depth > 0 {
                                if let Some(text) = pending_actual_text.take() {
                                    out.push_str(&text);
                                }
                            } else if form_depth < MAX_FORM_DEPTH {
                                if let Some(name) = operands.last().and_then(PdfObj::as_name) {
                                    if let Some(xo_ref) = xobjects.get(name).cloned() {
                                        if let Some(PdfObj::Stream {
                                            dict,
                                            data_start,
                                            data_end,
                                        }) = self.resolve(&xo_ref, 0)
                                        {
                                            if dict
                                                .get(b"Subtype".as_slice())
                                                .and_then(PdfObj::as_name)
                                                == Some(b"Form")
                                            {
                                                let form_obj_num = match xo_ref {
                                                    PdfObj::Ref(num, _) => Some(num),
                                                    _ => None,
                                                };
                                                if self.form_invocations >= MAX_FORM_INVOCATIONS
                                                    || form_obj_num.is_some_and(|n| active_forms.contains(&n))
                                                {
                                                    self.saw_stream_error = true;
                                                    break;
                                                }
                                                self.form_invocations += 1;
                                                if dict.get(b"Filter".as_slice()).is_none()
                                                    && self
                                                        .total_content_bytes
                                                        .saturating_add(
                                                            data_end.saturating_sub(data_start),
                                                        )
                                                        > MAX_CONTENT_BYTES
                                                {
                                                    self.saw_stream_error = true;
                                                    break;
                                                }
                                                if let Some(form_bytes) =
                                                    self.decode_stream_bytes(&dict, data_start, data_end, 0)
                                                {
                                                    if !self.charge_content_bytes(form_bytes.len())
                                                    {
                                                        break;
                                                    }
                                                    let form_res = match dict.get(b"Resources".as_slice()).cloned() {
                                                        Some(res_ref) => match self.resolve(&res_ref, 0) {
                                                            Some(resolved) => Some(resolved),
                                                            None => {
                                                                self.saw_stream_error = true;
                                                                None
                                                            }
                                                        },
                                                        None => None,
                                                    };
                                                    let local_fonts = form_res
                                                        .as_ref()
                                                        .map(|res| self.load_resource_subdict(Some(res), b"Font", false))
                                                        .unwrap_or_default();
                                                    let local_xobjects = form_res
                                                        .as_ref()
                                                        .map(|res| {
                                                            self.load_resource_subdict(Some(res), b"XObject", false)
                                                        })
                                                        .unwrap_or_default();
                                                    let local_props = form_res
                                                        .as_ref()
                                                        .map(|res| {
                                                            self.load_resource_subdict(Some(res), b"Properties", true)
                                                        })
                                                        .unwrap_or_default();
                                                    let local_gs = form_res
                                                        .as_ref()
                                                        .map(|res| {
                                                            self.load_resource_subdict(Some(res), b"ExtGState", false)
                                                        })
                                                        .unwrap_or_default();
                                                    let form_fonts_overlay =
                                                        (!local_fonts.is_empty()).then(|| fonts.overlay(&local_fonts));
                                                    let form_xobjects_overlay = (!local_xobjects.is_empty())
                                                        .then(|| xobjects.overlay(&local_xobjects));
                                                    let form_props_overlay = (!local_props.is_empty())
                                                        .then(|| properties.overlay(&local_props));
                                                    let form_gs_overlay = (!local_gs.is_empty())
                                                        .then(|| extgstates.overlay(&local_gs));
                                                    if let Some(num) = form_obj_num {
                                                        active_forms.push(num);
                                                    }
                                                    let form_matrix = dict
                                                        .get(b"Matrix".as_slice())
                                                        .cloned()
                                                        .and_then(|m| self.resolve(&m, 0));
                                                    let form_ctm = mat_mul(
                                                        parse_pdf_matrix(form_matrix.as_ref()),
                                                        ctm,
                                                    );
                                                    let sub = self.interpret_content_stream(
                                                        &form_bytes,
                                                        form_fonts_overlay.as_ref().unwrap_or(fonts),
                                                        form_xobjects_overlay.as_ref().unwrap_or(xobjects),
                                                        form_props_overlay.as_ref().unwrap_or(properties),
                                                        form_gs_overlay.as_ref().unwrap_or(extgstates),
                                                        form_depth + 1,
                                                        current_font.clone(),
                                                        form_ctm,
                                                        active_forms,
                                                    );
                                                    if form_obj_num.is_some() {
                                                        active_forms.pop();
                                                    }
                                                    if !sub.is_empty() {
                                                        push_break(&mut out, '\n');
                                                        out.push_str(&sub);
                                                    }
                                                } else {
                                                    self.saw_stream_error = true;
                                                }
                                            }
                                        } else {
                                            self.saw_stream_error = true;
                                        }
                                    } else {
                                        self.saw_stream_error = true;
                                    }
                                }
                            } else {
                                self.saw_stream_error = true;
                            }
                        }
                        b"gs" => {
                            if let Some(gs_name) = operands.last().and_then(PdfObj::as_name) {
                                if let Some(gs_ref) = extgstates.get(gs_name).cloned() {
                                    match self.resolve(&gs_ref, 0) {
                                        Some(PdfObj::Dict(entry_dict)) => {
                                            if let Some(font_entry) =
                                                entry_dict.get(b"Font".as_slice()).cloned()
                                            {
                                                let resolved_font = match self.resolve(&font_entry, 0)
                                                {
                                                    Some(PdfObj::Array(arr)) => arr
                                                        .first()
                                                        .and_then(|fref| self.resolve_font_ref(fref)),
                                                    _ => None,
                                                };
                                                if let Some(font) = resolved_font {
                                                    current_font = Some(font);
                                                } else {
                                                    self.saw_stream_error = true;
                                                    break;
                                                }
                                            }
                                        }
                                        None => {
                                            self.saw_stream_error = true;
                                            break;
                                        }
                                        _ => {}
                                    }
                                }
                            }
                        }
                        b"BMC" => {
                            mc_actual_stack.push(false);
                        }
                        b"BDC" => {
                            let resolved_prop = match operands.last() {
                                Some(PdfObj::Dict(d)) => Some(PdfObj::Dict(d.clone())),
                                Some(PdfObj::Name(name)) => match properties.get(name).cloned() {
                                    Some(prop_ref) => match self.resolve(&prop_ref, 0) {
                                        Some(resolved) => Some(resolved),
                                        None => {
                                            self.saw_stream_error = true;
                                            break;
                                        }
                                    },
                                    None => None,
                                },
                                _ => None,
                            };
                            if let Some(PdfObj::Dict(d)) = resolved_prop {
                                if let Some(val) = d.get(b"ActualText".as_slice()).cloned() {
                                    match self.resolve(&val, 0) {
                                        Some(PdfObj::Str(bytes)) => {
                                            self.saw_actual_text_replacement = true;
                                            if actual_text_depth == 0 {
                                                pending_actual_text =
                                                    Some(decode_pdf_text_string(&bytes));
                                            }
                                            mc_actual_stack.push(true);
                                            actual_text_depth += 1;
                                        }
                                        _ => {
                                            self.saw_stream_error = true;
                                            break;
                                        }
                                    }
                                } else {
                                    mc_actual_stack.push(false);
                                }
                            } else {
                                mc_actual_stack.push(false);
                            }
                        }
                        b"EMC" => {
                            if mc_actual_stack.pop() == Some(true) {
                                actual_text_depth = actual_text_depth.saturating_sub(1);
                                if actual_text_depth == 0 {
                                    if let Some(text) = pending_actual_text.take() {
                                        out.push_str(&text);
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                    operands.clear();
                }
            }
        }

        out
    }
}

fn push_break(out: &mut String, ch: char) {
    if !out.is_empty() && !out.ends_with(char::is_whitespace) {
        out.push(ch);
    }
}

struct ScopeMap<'a, V> {
    local: &'a HashMap<Vec<u8>, V>,
    parent: Option<&'a ScopeMap<'a, V>>,
}

impl<'a, V> ScopeMap<'a, V> {
    fn root(local: &'a HashMap<Vec<u8>, V>) -> Self {
        Self { local, parent: None }
    }

    fn overlay(&'a self, local: &'a HashMap<Vec<u8>, V>) -> Self {
        Self { local, parent: Some(self) }
    }

    fn get(&self, key: &[u8]) -> Option<&'a V> {
        self.get_with_scope_id(key).map(|(_, val)| val)
    }

    fn get_with_scope_id(&self, key: &[u8]) -> Option<(usize, &'a V)> {
        let mut cur = Some(self);
        while let Some(scope) = cur {
            if let Some(val) = scope.local.get(key) {
                return Some((scope.local as *const HashMap<Vec<u8>, V> as usize, val));
            }
            cur = scope.parent;
        }
        None
    }
}

// ---------------------------------------------------------------------------
// Fonts, Encodings, and ToUnicode CMap
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default)]
enum BaseEncoding {
    #[default]
    WinAnsi,
    Standard,
    MacRoman,
    PdfDoc,
    Identity,
}

impl BaseEncoding {
    fn from_name(name: &[u8]) -> Option<Self> {
        match name {
            b"WinAnsiEncoding" => Some(BaseEncoding::WinAnsi),
            b"StandardEncoding" => Some(BaseEncoding::Standard),
            b"MacRomanEncoding" => Some(BaseEncoding::MacRoman),
            b"PDFDocEncoding" => Some(BaseEncoding::PdfDoc),
            b"Identity-H" | b"Identity-V" => Some(BaseEncoding::Identity),
            _ => None,
        }
    }
}

fn is_standard_latin_font(name: &[u8]) -> bool {
    matches!(
        name,
        b"Courier"
            | b"Courier-Bold"
            | b"Courier-Oblique"
            | b"Courier-BoldOblique"
            | b"Helvetica"
            | b"Helvetica-Bold"
            | b"Helvetica-Oblique"
            | b"Helvetica-BoldOblique"
            | b"Times-Roman"
            | b"Times-Bold"
            | b"Times-Italic"
            | b"Times-BoldItalic"
    )
}

#[derive(Debug, Default)]
struct ToUnicodeCMap {
    map_1: HashMap<u8, String>,
    map_2: HashMap<u16, String>,
    code_lengths: Vec<usize>,
    expanded_bytes: usize,
}

#[derive(Debug, Default)]
struct FontInfo {
    to_unicode: Option<Arc<ToUnicodeCMap>>,
    base_encoding: BaseEncoding,
    differences: HashMap<u8, Option<String>>,
    is_type0: bool,
    unsupported_encoding: bool,
}

impl FontInfo {
    fn cache_weight(&self) -> usize {
        self.to_unicode
            .as_ref()
            .map_or(0, |c| c.expanded_bytes)
            .saturating_add(self.differences.len().saturating_mul(32))
            .saturating_add(32)
    }
}

fn decode_font_bytes(bytes: &[u8], font: Option<&FontInfo>, out: &mut String) -> bool {
    if let Some(f) = font {
        if let Some(cmap) = &f.to_unicode {
            let prefer_two = cmap.code_lengths.contains(&2)
                || (!cmap.map_2.is_empty() && cmap.map_1.is_empty())
                || f.is_type0;
            let mut i = 0usize;
            while i < bytes.len() {
                if prefer_two && i + 1 < bytes.len() {
                    let code2 = u16::from_be_bytes([bytes[i], bytes[i + 1]]);
                    if let Some(mapped) = cmap.map_2.get(&code2) {
                        out.push_str(mapped);
                        i += 2;
                        continue;
                    }
                }
                if let Some(mapped) = cmap.map_1.get(&bytes[i]) {
                    out.push_str(mapped);
                    i += 1;
                    continue;
                }
                if !prefer_two && i + 1 < bytes.len() {
                    let code2 = u16::from_be_bytes([bytes[i], bytes[i + 1]]);
                    if let Some(mapped) = cmap.map_2.get(&code2) {
                        out.push_str(mapped);
                        i += 2;
                        continue;
                    }
                }
                if prefer_two && i + 1 < bytes.len() {
                    if f.is_type0 {
                        return false;
                    }
                    let code2 = u16::from_be_bytes([bytes[i], bytes[i + 1]]);
                    if let Some(ch) = char::from_u32(code2 as u32) {
                        if !ch.is_control() {
                            out.push(ch);
                        }
                    }
                    i += 2;
                } else if let Some(diff) = f.differences.get(&bytes[i]) {
                    match diff {
                        Some(s) => out.push_str(s),
                        None => return false,
                    }
                    i += 1;
                } else if f.is_type0 {
                    return false;
                } else {
                    out.push(decode_single_byte(bytes[i], f));
                    i += 1;
                }
            }
            return true;
        }

        if f.is_type0 || matches!(f.base_encoding, BaseEncoding::Identity) {
            return false;
        }

        for &b in bytes {
            if let Some(diff) = f.differences.get(&b) {
                match diff {
                    Some(s) => out.push_str(s),
                    None => return false,
                }
            } else if f.unsupported_encoding {
                return false;
            } else {
                out.push(decode_single_byte(b, f));
            }
        }
        return true;
    }

    for &b in bytes {
        out.push(decode_winansi_byte(b));
    }
    true
}

fn decode_single_byte(b: u8, font: &FontInfo) -> char {
    match font.base_encoding {
        BaseEncoding::WinAnsi | BaseEncoding::Identity => decode_winansi_byte(b),
        BaseEncoding::Standard => decode_standard_byte(b),
        BaseEncoding::MacRoman => decode_macroman_byte(b),
        BaseEncoding::PdfDoc => decode_pdfdoc_byte(b),
    }
}

fn decode_standard_byte(b: u8) -> char {
    match b {
        0x27 => '\u{2019}',
        0x60 => '\u{2018}',
        0xA1 => '\u{00A1}',
        0xA2 => '\u{00A2}',
        0xA3 => '\u{00A3}',
        0xA4 => '\u{2044}',
        0xA5 => '\u{00A5}',
        0xA6 => '\u{0192}',
        0xA7 => '\u{00A7}',
        0xA8 => '\u{00A4}',
        0xA9 => '\'',
        0xAA => '\u{201C}',
        0xAB => '\u{00AB}',
        0xAC => '\u{2039}',
        0xAD => '\u{203A}',
        0xAE => '\u{FB01}',
        0xAF => '\u{FB02}',
        0xB1 => '\u{2013}',
        0xB2 => '\u{2020}',
        0xB3 => '\u{2021}',
        0xB4 => '\u{00B7}',
        0xB6 => '\u{00B6}',
        0xB7 => '\u{2022}',
        0xB8 => '\u{201A}',
        0xB9 => '\u{201E}',
        0xBA => '\u{201D}',
        0xBB => '\u{00BB}',
        0xBC => '\u{2026}',
        0xBD => '\u{2030}',
        0xBF => '\u{00BF}',
        0xC1 => '`',
        0xC2 => '\u{00B4}',
        0xC3 => '\u{02C6}',
        0xC4 => '\u{02DC}',
        0xC5 => '\u{00AF}',
        0xC6 => '\u{02D8}',
        0xC7 => '\u{02D9}',
        0xC8 => '\u{00A8}',
        0xCA => '\u{02DA}',
        0xCB => '\u{00B8}',
        0xCD => '\u{02DD}',
        0xCE => '\u{02DB}',
        0xCF => '\u{02C7}',
        0xD0 => '\u{2014}',
        0xE1 => '\u{00C6}',
        0xE3 => '\u{00AA}',
        0xE8 => '\u{0141}',
        0xE9 => '\u{00D8}',
        0xEA => '\u{0152}',
        0xEB => '\u{00BA}',
        0xF1 => '\u{00E6}',
        0xF5 => '\u{0131}',
        0xF8 => '\u{0142}',
        0xF9 => '\u{00F8}',
        0xFA => '\u{0153}',
        0xFB => '\u{00DF}',
        0x20..=0x7E => b as char,
        _ => '\u{FFFD}',
    }
}

fn decode_winansi_byte(b: u8) -> char {
    match b {
        0x80 => '\u{20AC}',
        0x82 => '\u{201A}',
        0x83 => '\u{0192}',
        0x84 => '\u{201E}',
        0x85 => '\u{2026}',
        0x86 => '\u{2020}',
        0x87 => '\u{2021}',
        0x88 => '\u{02C6}',
        0x89 => '\u{2030}',
        0x8A => '\u{0160}',
        0x8B => '\u{2039}',
        0x8C => '\u{0152}',
        0x8E => '\u{017D}',
        0x91 => '\u{2018}',
        0x92 => '\u{2019}',
        0x93 => '\u{201C}',
        0x94 => '\u{201D}',
        0x95 => '\u{2022}',
        0x96 => '\u{2013}',
        0x97 => '\u{2014}',
        0x98 => '\u{02DC}',
        0x99 => '\u{2122}',
        0x9A => '\u{0161}',
        0x9B => '\u{203A}',
        0x9C => '\u{0153}',
        0x9E => '\u{017E}',
        0x9F => '\u{0178}',
        other => other as char,
    }
}

// Matches PDF.js / unpdf MacRomanEncoding: ISO 32000-1 Annex D (0xDB = currency, 0xCA = space)
// plus the 15 Mac OS Roman additions (ISO 32000-1 Table 115, e.g. 0xB9 = pi) for reader parity.
const MAC_ROMAN_HIGH: [char; 128] = [
    '\u{00C4}', '\u{00C5}', '\u{00C7}', '\u{00C9}', '\u{00D1}', '\u{00D6}', '\u{00DC}', '\u{00E1}',
    '\u{00E0}', '\u{00E2}', '\u{00E4}', '\u{00E3}', '\u{00E5}', '\u{00E7}', '\u{00E9}', '\u{00E8}',
    '\u{00EA}', '\u{00EB}', '\u{00ED}', '\u{00EC}', '\u{00EE}', '\u{00EF}', '\u{00F1}', '\u{00F3}',
    '\u{00F2}', '\u{00F4}', '\u{00F6}', '\u{00F5}', '\u{00FA}', '\u{00F9}', '\u{00FB}', '\u{00FC}',
    '\u{2020}', '\u{00B0}', '\u{00A2}', '\u{00A3}', '\u{00A7}', '\u{2022}', '\u{00B6}', '\u{00DF}',
    '\u{00AE}', '\u{00A9}', '\u{2122}', '\u{00B4}', '\u{00A8}', '\u{2260}', '\u{00C6}', '\u{00D8}',
    '\u{221E}', '\u{00B1}', '\u{2264}', '\u{2265}', '\u{00A5}', '\u{00B5}', '\u{2202}', '\u{2211}',
    '\u{220F}', '\u{03C0}', '\u{222B}', '\u{00AA}', '\u{00BA}', '\u{03A9}', '\u{00E6}', '\u{00F8}',
    '\u{00BF}', '\u{00A1}', '\u{00AC}', '\u{221A}', '\u{0192}', '\u{2248}', '\u{2206}', '\u{00AB}',
    '\u{00BB}', '\u{2026}', ' ',        '\u{00C0}', '\u{00C3}', '\u{00D5}', '\u{0152}', '\u{0153}',
    '\u{2013}', '\u{2014}', '\u{201C}', '\u{201D}', '\u{2018}', '\u{2019}', '\u{00F7}', '\u{25CA}',
    '\u{00FF}', '\u{0178}', '\u{2044}', '\u{00A4}', '\u{2039}', '\u{203A}', '\u{FB01}', '\u{FB02}',
    '\u{2021}', '\u{00B7}', '\u{201A}', '\u{201E}', '\u{2030}', '\u{00C2}', '\u{00CA}', '\u{00C1}',
    '\u{00CB}', '\u{00C8}', '\u{00CD}', '\u{00CE}', '\u{00CF}', '\u{00CC}', '\u{00D3}', '\u{00D4}',
    '\u{F8FF}', '\u{00D2}', '\u{00DA}', '\u{00DB}', '\u{00D9}', '\u{0131}', '\u{02C6}', '\u{02DC}',
    '\u{00AF}', '\u{02D8}', '\u{02D9}', '\u{02DA}', '\u{00B8}', '\u{02DD}', '\u{02DB}', '\u{02C7}',
];

fn decode_macroman_byte(b: u8) -> char {
    if b < 0x80 {
        b as char
    } else {
        MAC_ROMAN_HIGH[(b - 0x80) as usize]
    }
}

fn decode_pdfdoc_byte(b: u8) -> char {
    match b {
        0x18 => '\u{02D8}',
        0x19 => '\u{02C7}',
        0x1A => '\u{02C6}',
        0x1B => '\u{02D9}',
        0x1C => '\u{02DD}',
        0x1D => '\u{02DB}',
        0x1E => '\u{02DA}',
        0x1F => '\u{02DC}',
        0x80 => '\u{2022}',
        0x81 => '\u{2020}',
        0x82 => '\u{2021}',
        0x83 => '\u{2026}',
        0x84 => '\u{2014}',
        0x85 => '\u{2013}',
        0x86 => '\u{0192}',
        0x87 => '\u{2044}',
        0x88 => '\u{2039}',
        0x89 => '\u{203A}',
        0x8A => '\u{2212}',
        0x8B => '\u{2030}',
        0x8C => '\u{201E}',
        0x8D => '\u{201C}',
        0x8E => '\u{201D}',
        0x8F => '\u{2018}',
        0x90 => '\u{2019}',
        0x91 => '\u{201A}',
        0x92 => '\u{2122}',
        0x93 => '\u{FB01}',
        0x94 => '\u{FB02}',
        0x95 => '\u{0141}',
        0x96 => '\u{0152}',
        0x97 => '\u{0160}',
        0x98 => '\u{0178}',
        0x99 => '\u{017D}',
        0x9A => '\u{0131}',
        0x9B => '\u{0142}',
        0x9C => '\u{0153}',
        0x9D => '\u{0161}',
        0x9E => '\u{017E}',
        0xA0 => '\u{20AC}',
        other => other as char,
    }
}

fn decode_pdf_text_string(bytes: &[u8]) -> String {
    if bytes.starts_with(&[0xFE, 0xFF]) {
        return decode_utf16be(&bytes[2..]);
    }
    if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(&bytes[3..]).into_owned();
    }
    bytes.iter().map(|&b| decode_pdfdoc_byte(b)).collect()
}

fn decode_utf16be(bytes: &[u8]) -> String {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|c| u16::from_be_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16_lossy(&units)
}

fn parse_tounicode_cmap(data: &[u8], remaining_budget: usize) -> Option<ToUnicodeCMap> {
    let budget = remaining_budget.min(MAX_CMAP_EXPANDED_BYTES);
    let mut cmap = ToUnicodeCMap::default();
    let mut p = Parser::new(data, 0);
    let mut token_count = 0usize;
    let next_tok = |parser: &mut Parser<'_>, count: &mut usize| -> Option<Result<ContentToken, ()>> {
        let tok = parser.next_content_token()?;
        *count += 1;
        if *count > MAX_CMAP_TOKENS {
            Some(Err(()))
        } else {
            Some(Ok(tok))
        }
    };

    while let Some(res) = next_tok(&mut p, &mut token_count) {
        let Ok(tok) = res else {
            return None;
        };
        let ContentToken::Op(op) = tok else {
            continue;
        };
        match op.as_slice() {
            b"begincodespacerange" => {
                let mut first_len: Option<usize> = None;
                while let Some(r) = next_tok(&mut p, &mut token_count) {
                    let Ok(t) = r else {
                        return None;
                    };
                    match t {
                        ContentToken::Op(o) if o == b"endcodespacerange" => break,
                        ContentToken::Obj(PdfObj::Str(s)) => {
                            if let Some(lo_len) = first_len.take() {
                                if !cmap.code_lengths.contains(&lo_len) {
                                    cmap.code_lengths.push(lo_len);
                                }
                            } else {
                                first_len = Some(s.len());
                            }
                        }
                        _ => first_len = None,
                    }
                }
            }
            b"beginbfchar" => {
                let mut pending_src: Option<Vec<u8>> = None;
                while let Some(r) = next_tok(&mut p, &mut token_count) {
                    let Ok(t) = r else {
                        return None;
                    };
                    match t {
                        ContentToken::Op(o) if o == b"endbfchar" => break,
                        ContentToken::Obj(PdfObj::Str(bytes)) => {
                            if let Some(src) = pending_src.take() {
                                let dst_str = decode_cmap_dest(&bytes);
                                if !insert_cmap_entry(&mut cmap, &src, dst_str, budget) {
                                    return None;
                                }
                            } else {
                                pending_src = Some(bytes);
                            }
                        }
                        _ => pending_src = None,
                    }
                }
            }
            b"beginbfrange" => {
                let mut start_opt: Option<Vec<u8>> = None;
                let mut end_opt: Option<Vec<u8>> = None;
                while let Some(r) = next_tok(&mut p, &mut token_count) {
                    let Ok(t) = r else {
                        return None;
                    };
                    if matches!(&t, ContentToken::Op(o) if o == b"endbfrange") {
                        break;
                    }
                    if start_opt.is_none() {
                        if let ContentToken::Obj(PdfObj::Str(s)) = t {
                            start_opt = Some(s);
                        }
                        continue;
                    }
                    if end_opt.is_none() {
                        if let ContentToken::Obj(PdfObj::Str(s)) = t {
                            end_opt = Some(s);
                        } else {
                            start_opt = None;
                        }
                        continue;
                    }
                    let start_bytes = start_opt.take().unwrap();
                    let end_bytes = end_opt.take().unwrap();
                    let code_len = start_bytes.len();
                    let start_code = read_be_uint(&start_bytes) as u32;
                    let end_code = read_be_uint(&end_bytes) as u32;
                    if end_code >= start_code && (end_code - start_code) <= MAX_CMAP_RANGE {
                        match t {
                            ContentToken::Obj(PdfObj::Str(dst_start)) => {
                                let mut dst_units: Vec<u16> =
                                    if dst_start.len() >= 2 && dst_start.len() % 2 == 0 {
                                        dst_start
                                            .chunks_exact(2)
                                            .map(|c| u16::from_be_bytes([c[0], c[1]]))
                                            .collect()
                                    } else if dst_start.len() == 1 {
                                        vec![dst_start[0] as u16]
                                    } else {
                                        Vec::new()
                                    };
                                if !dst_units.is_empty() {
                                    let count = (end_code - start_code) as usize + 1;
                                    let est_entry =
                                        dst_units.len().saturating_mul(2).saturating_add(32);
                                    if cmap
                                        .expanded_bytes
                                        .saturating_add(count.saturating_mul(est_entry))
                                        > budget
                                    {
                                        return None;
                                    }
                                    for code in start_code..=end_code {
                                        let s = String::from_utf16_lossy(&dst_units);
                                        if !insert_cmap_code(&mut cmap, code_len, code, s, budget) {
                                            return None;
                                        }
                                        if let Some(last) = dst_units.last_mut() {
                                            *last = last.wrapping_add(1);
                                        }
                                    }
                                }
                            }
                            ContentToken::Obj(PdfObj::Array(arr)) => {
                                for (offset, entry) in arr.iter().enumerate() {
                                    let code = start_code.saturating_add(offset as u32);
                                    if code > end_code {
                                        break;
                                    }
                                    if let PdfObj::Str(dst_bytes) = entry {
                                        let s = decode_cmap_dest(dst_bytes);
                                        if !insert_cmap_code(&mut cmap, code_len, code, s, budget) {
                                            return None;
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
    }

    Some(cmap)
}

fn decode_cmap_dest(bytes: &[u8]) -> String {
    if bytes.len() >= 2 && bytes.len() % 2 == 0 {
        decode_utf16be(bytes)
    } else if bytes.len() == 1 {
        (bytes[0] as char).to_string()
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

fn insert_cmap_entry(cmap: &mut ToUnicodeCMap, src: &[u8], dst: String, budget: usize) -> bool {
    let code = read_be_uint(src) as u32;
    insert_cmap_code(cmap, src.len(), code, dst, budget)
}

fn insert_cmap_code(
    cmap: &mut ToUnicodeCMap,
    code_len: usize,
    code: u32,
    dst: String,
    budget: usize,
) -> bool {
    let cost = dst.len().saturating_add(32);
    if cmap.expanded_bytes.saturating_add(cost) > budget {
        return false;
    }
    if code_len == 1 {
        cmap.expanded_bytes += cost;
        cmap.map_1.insert(code as u8, dst);
    } else if code_len == 2 {
        cmap.expanded_bytes += cost;
        cmap.map_2.insert(code as u16, dst);
    }
    true
}

fn glyph_name_to_str(name: &[u8]) -> Option<String> {
    let s = std::str::from_utf8(name).ok()?;
    if s.len() == 1 {
        return Some(s.to_string());
    }
    if let Some(hex) = s.strip_prefix("uni") {
        if hex.len() == 4 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            if let Ok(cp) = u32::from_str_radix(hex, 16) {
                return char::from_u32(cp).map(|c| c.to_string());
            }
        }
    }
    let mapped = match s {
        "space" | "nbspace" => " ",
        "exclam" => "!",
        "quotedbl" => "\"",
        "numbersign" => "#",
        "dollar" => "$",
        "percent" => "%",
        "ampersand" => "&",
        "quotesingle" => "'",
        "parenleft" => "(",
        "parenright" => ")",
        "asterisk" => "*",
        "plus" => "+",
        "comma" => ",",
        "hyphen" | "minus" => "-",
        "period" => ".",
        "slash" => "/",
        "zero" => "0",
        "one" => "1",
        "two" => "2",
        "three" => "3",
        "four" => "4",
        "five" => "5",
        "six" => "6",
        "seven" => "7",
        "eight" => "8",
        "nine" => "9",
        "colon" => ":",
        "semicolon" => ";",
        "less" => "<",
        "equal" => "=",
        "greater" => ">",
        "question" => "?",
        "at" => "@",
        "bracketleft" => "[",
        "backslash" => "\\",
        "bracketright" => "]",
        "asciicircum" => "^",
        "underscore" => "_",
        "grave" => "`",
        "braceleft" => "{",
        "bar" => "|",
        "braceright" => "}",
        "asciitilde" => "~",
        "endash" => "\u{2013}",
        "emdash" => "\u{2014}",
        "quoteleft" => "\u{2018}",
        "quoteright" => "\u{2019}",
        "quotedblleft" => "\u{201C}",
        "quotedblright" => "\u{201D}",
        "bullet" => "\u{2022}",
        "ellipsis" => "\u{2026}",
        "fi" => "fi",
        "fl" => "fl",
        "ff" => "ff",
        "ffi" => "ffi",
        "ffl" => "ffl",
        _ => return None,
    };
    Some(mapped.to_string())
}

// ---------------------------------------------------------------------------
// Stream Filters & Predictors
// ---------------------------------------------------------------------------

fn decompress_flate(data: &[u8], limit: usize) -> Option<Vec<u8>> {
    let trimmed = trim_leading_ws(data);
    if let Some(v) = read_bounded(ZlibDecoder::new(trimmed), limit) {
        return Some(v);
    }
    read_bounded(DeflateDecoder::new(trimmed), limit)
}

fn read_bounded<R: Read>(mut reader: R, limit: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => return Some(out),
            Ok(n) => {
                if out.len().saturating_add(n) > limit {
                    return None;
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(_) => {
                // Some PDFs omit zlib Adler32 trailer; accept partial output only if non-empty?
                // Be strict on corrupt streams so we fall back cleanly if needed.
                return None;
            }
        }
    }
}

fn trim_leading_ws(mut data: &[u8]) -> &[u8] {
    while let Some(&first) = data.first() {
        if first == b' ' || first == b'\t' || first == b'\r' || first == b'\n' {
            data = &data[1..];
        } else {
            break;
        }
    }
    data
}

fn apply_predictor(data: &[u8], parms: &BTreeMap<Vec<u8>, PdfObj>) -> Option<Vec<u8>> {
    let predictor = parms
        .get(b"Predictor".as_slice())
        .and_then(PdfObj::as_int)
        .unwrap_or(1);
    if predictor <= 1 {
        return Some(data.to_vec());
    }

    let columns = usize::try_from(
        parms
            .get(b"Columns".as_slice())
            .and_then(PdfObj::as_int)
            .unwrap_or(1),
    )
    .ok()?;
    let colors = usize::try_from(
        parms
            .get(b"Colors".as_slice())
            .and_then(PdfObj::as_int)
            .unwrap_or(1),
    )
    .ok()?;
    let bpc = usize::try_from(
        parms
            .get(b"BitsPerComponent".as_slice())
            .and_then(PdfObj::as_int)
            .unwrap_or(8),
    )
    .ok()?;

    if columns == 0 || colors == 0 || bpc == 0 {
        return None;
    }
    let bpp = (colors.checked_mul(bpc)? + 7) / 8;
    let row_bytes = (columns.checked_mul(colors)?.checked_mul(bpc)? + 7) / 8;
    if row_bytes == 0 || row_bytes > 1024 * 1024 {
        return None;
    }

    if predictor == 2 {
        if bpc != 8 {
            return None;
        }
        let mut out = data.to_vec();
        for row in out.chunks_mut(row_bytes) {
            for i in bpp..row.len() {
                row[i] = row[i].wrapping_add(row[i - bpp]);
            }
        }
        return Some(out);
    }

    if (10..=15).contains(&predictor) {
        let stride = row_bytes + 1;
        let mut out = Vec::with_capacity(data.len());
        let mut prev_row = vec![0u8; row_bytes];
        let mut cur_row = vec![0u8; row_bytes];
        let mut pos = 0;

        while pos + stride <= data.len() {
            let filter = data[pos];
            let src = &data[pos + 1..pos + stride];
            for i in 0..row_bytes {
                let left = if i >= bpp { cur_row[i - bpp] } else { 0 };
                let up = prev_row[i];
                let up_left = if i >= bpp { prev_row[i - bpp] } else { 0 };
                cur_row[i] = match filter {
                    0 => src[i],
                    1 => src[i].wrapping_add(left),
                    2 => src[i].wrapping_add(up),
                    3 => src[i].wrapping_add(((left as u16 + up as u16) / 2) as u8),
                    4 => src[i].wrapping_add(paeth_predictor(left, up, up_left)),
                    _ => return None,
                };
            }
            out.extend_from_slice(&cur_row);
            prev_row.copy_from_slice(&cur_row);
            pos += stride;
        }
        return Some(out);
    }

    None
}

fn paeth_predictor(a: u8, b: u8, c: u8) -> u8 {
    let ia = a as i32;
    let ib = b as i32;
    let ic = c as i32;
    let p = ia + ib - ic;
    let pa = (p - ia).abs();
    let pb = (p - ib).abs();
    let pc = (p - ic).abs();
    if pa <= pb && pa <= pc {
        a
    } else if pb <= pc {
        b
    } else {
        c
    }
}

fn decode_ascii_hex(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() / 2);
    let mut hi: Option<u8> = None;
    for &b in data {
        if b == b'>' {
            break;
        }
        if let Some(val) = hex_val(b) {
            if let Some(h) = hi.take() {
                out.push((h << 4) | val);
            } else {
                hi = Some(val);
            }
        }
    }
    if let Some(h) = hi {
        out.push(h << 4);
    }
    out
}

fn decode_ascii85(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(data.len());
    let mut group = [0u32; 5];
    let mut count = 0usize;
    let mut i = 0;
    while i < data.len() {
        let b = data[i];
        i += 1;
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'~' {
            break;
        }
        if b == b'z' && count == 0 {
            out.extend_from_slice(&[0, 0, 0, 0]);
            continue;
        }
        if !(b'!'..=b'u').contains(&b) {
            return None;
        }
        group[count] = (b - b'!') as u32;
        count += 1;
        if count == 5 {
            let val = group[0]
                .checked_mul(85u32.pow(4))?
                .checked_add(group[1] * 85u32.pow(3))?
                .checked_add(group[2] * 85u32.pow(2))?
                .checked_add(group[3] * 85)?
                .checked_add(group[4])?;
            out.extend_from_slice(&val.to_be_bytes());
            count = 0;
        }
    }
    if count > 1 {
        for slot in group.iter_mut().skip(count) {
            *slot = 84;
        }
        let val = group[0]
            .checked_mul(85u32.pow(4))?
            .checked_add(group[1] * 85u32.pow(3))?
            .checked_add(group[2] * 85u32.pow(2))?
            .checked_add(group[3] * 85)?
            .checked_add(group[4])?;
        let bytes = val.to_be_bytes();
        out.extend_from_slice(&bytes[..count - 1]);
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Low-level PDF Tokenizer & Object Parser
// ---------------------------------------------------------------------------

enum ContentToken {
    Obj(PdfObj),
    Op(Vec<u8>),
}

struct Parser<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Parser<'a> {
    fn new(data: &'a [u8], pos: usize) -> Self {
        Self { data, pos }
    }

    fn peek(&self) -> Option<&u8> {
        self.data.get(self.pos)
    }

    fn starts_with(&self, needle: &[u8]) -> bool {
        self.data[self.pos..].starts_with(needle)
    }

    fn skip_ws_and_comments(&mut self) {
        while self.pos < self.data.len() {
            let b = self.data[self.pos];
            if is_pdf_ws(b) {
                self.pos += 1;
            } else if b == b'%' {
                while self.pos < self.data.len()
                    && self.data[self.pos] != b'\n'
                    && self.data[self.pos] != b'\r'
                {
                    self.pos += 1;
                }
            } else {
                break;
            }
        }
    }

    fn parse_uint(&mut self) -> Option<u64> {
        self.skip_ws_and_comments();
        let start = self.pos;
        while self.pos < self.data.len() && self.data[self.pos].is_ascii_digit() {
            self.pos += 1;
        }
        if self.pos == start {
            return None;
        }
        std::str::from_utf8(&self.data[start..self.pos])
            .ok()?
            .parse()
            .ok()
    }

    fn parse_obj(&mut self, depth: usize) -> Option<PdfObj> {
        if depth >= MAX_RECURSION {
            return None;
        }
        self.skip_ws_and_comments();
        let &b = self.peek()?;
        match b {
            b'(' => Some(PdfObj::Str(self.parse_literal_string())),
            b'<' => {
                if self.starts_with(b"<<") {
                    self.parse_dict(depth + 1)
                } else {
                    Some(PdfObj::Str(self.parse_hex_string()))
                }
            }
            b'[' => self.parse_array(depth + 1),
            b'/' => Some(PdfObj::Name(self.parse_name())),
            b'+' | b'-' | b'.' | b'0'..=b'9' => self.parse_number_or_ref(),
            _ => {
                let word = self.read_regular_word();
                match word.as_slice() {
                    b"true" | b"false" => Some(PdfObj::Bool),
                    b"null" => Some(PdfObj::Null),
                    _ => None,
                }
            }
        }
    }

    fn next_content_token(&mut self) -> Option<ContentToken> {
        self.skip_ws_and_comments();
        let &b = self.peek()?;
        match b {
            b'(' => Some(ContentToken::Obj(PdfObj::Str(self.parse_literal_string()))),
            b'<' => {
                if self.starts_with(b"<<") {
                    self.parse_dict(0).map(ContentToken::Obj)
                } else {
                    Some(ContentToken::Obj(PdfObj::Str(self.parse_hex_string())))
                }
            }
            b'[' => self.parse_array(0).map(ContentToken::Obj),
            b'/' => Some(ContentToken::Obj(PdfObj::Name(self.parse_name()))),
            b'+' | b'-' | b'.' | b'0'..=b'9' => {
                let start = self.pos;
                let word = self.read_regular_word();
                if let Ok(s) = std::str::from_utf8(&word) {
                    if let Ok(i) = s.parse::<i64>() {
                        return Some(ContentToken::Obj(PdfObj::Int(i)));
                    }
                    if let Ok(f) = s.parse::<f64>() {
                        return Some(ContentToken::Obj(PdfObj::Real(f)));
                    }
                }
                self.pos = start + word.len().max(1);
                Some(ContentToken::Op(word))
            }
            b'\'' | b'"' => {
                self.pos += 1;
                Some(ContentToken::Op(vec![b]))
            }
            b']' | b'>' | b')' => {
                // Unexpected delimiter in stream; advance to avoid infinite loop.
                self.pos += 1;
                self.next_content_token()
            }
            _ => {
                let word = self.read_regular_word();
                if word.is_empty() {
                    self.pos += 1;
                    return self.next_content_token();
                }
                match word.as_slice() {
                    b"true" | b"false" => Some(ContentToken::Obj(PdfObj::Bool)),
                    b"null" => Some(ContentToken::Obj(PdfObj::Null)),
                    _ => Some(ContentToken::Op(word)),
                }
            }
        }
    }

    fn parse_literal_string(&mut self) -> Vec<u8> {
        self.pos += 1; // skip '('
        let mut out = Vec::new();
        let mut paren_depth = 1usize;

        while self.pos < self.data.len() && paren_depth > 0 {
            let b = self.data[self.pos];
            self.pos += 1;
            match b {
                b'(' => {
                    paren_depth += 1;
                    out.push(b'(');
                }
                b')' => {
                    paren_depth -= 1;
                    if paren_depth > 0 {
                        out.push(b')');
                    }
                }
                b'\\' => {
                    if self.pos >= self.data.len() {
                        break;
                    }
                    let esc = self.data[self.pos];
                    self.pos += 1;
                    match esc {
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'b' => out.push(0x08),
                        b'f' => out.push(0x0C),
                        b'(' | b')' | b'\\' => out.push(esc),
                        b'\r' => {
                            if self.pos < self.data.len() && self.data[self.pos] == b'\n' {
                                self.pos += 1;
                            }
                        }
                        b'\n' => {}
                        b'0'..=b'7' => {
                            let mut val = (esc - b'0') as u32;
                            for _ in 0..2 {
                                if self.pos < self.data.len()
                                    && (b'0'..=b'7').contains(&self.data[self.pos])
                                {
                                    val = (val << 3) | (self.data[self.pos] - b'0') as u32;
                                    self.pos += 1;
                                } else {
                                    break;
                                }
                            }
                            out.push((val & 0xFF) as u8);
                        }
                        other => out.push(other),
                    }
                }
                b'\r' => {
                    if self.pos < self.data.len() && self.data[self.pos] == b'\n' {
                        self.pos += 1;
                    }
                    out.push(b'\n');
                }
                other => out.push(other),
            }
        }
        out
    }

    fn parse_hex_string(&mut self) -> Vec<u8> {
        self.pos += 1; // skip '<'
        let mut out = Vec::new();
        let mut hi: Option<u8> = None;
        while self.pos < self.data.len() {
            let b = self.data[self.pos];
            self.pos += 1;
            if b == b'>' {
                break;
            }
            if let Some(v) = hex_val(b) {
                if let Some(h) = hi.take() {
                    out.push((h << 4) | v);
                } else {
                    hi = Some(v);
                }
            }
        }
        if let Some(h) = hi {
            out.push(h << 4);
        }
        out
    }

    fn parse_name(&mut self) -> Vec<u8> {
        self.pos += 1; // skip '/'
        let mut out = Vec::new();
        while self.pos < self.data.len() {
            let b = self.data[self.pos];
            if is_pdf_ws(b) || is_pdf_delim(b) {
                break;
            }
            if b == b'#' && self.pos + 2 < self.data.len() {
                if let (Some(h), Some(l)) =
                    (hex_val(self.data[self.pos + 1]), hex_val(self.data[self.pos + 2]))
                {
                    out.push((h << 4) | l);
                    self.pos += 3;
                    continue;
                }
            }
            out.push(b);
            self.pos += 1;
        }
        out
    }

    fn parse_array(&mut self, depth: usize) -> Option<PdfObj> {
        if depth >= MAX_RECURSION {
            return None;
        }
        self.pos += 1; // skip '['
        let mut items = Vec::new();
        loop {
            self.skip_ws_and_comments();
            if self.pos >= self.data.len() {
                break;
            }
            if self.data[self.pos] == b']' {
                self.pos += 1;
                break;
            }
            if let Some(item) = self.parse_obj(depth + 1) {
                items.push(item);
            } else {
                // Skip unknown token inside array to avoid infinite loop
                let w = self.read_regular_word();
                if w.is_empty() {
                    self.pos += 1;
                }
            }
        }
        Some(PdfObj::Array(items))
    }

    fn parse_dict(&mut self, depth: usize) -> Option<PdfObj> {
        if depth >= MAX_RECURSION {
            return None;
        }
        self.pos += 2; // skip "<<"
        let mut map = BTreeMap::new();
        loop {
            self.skip_ws_and_comments();
            if self.pos >= self.data.len() {
                break;
            }
            if self.starts_with(b">>") {
                self.pos += 2;
                break;
            }
            if self.data[self.pos] != b'/' {
                self.pos += 1;
                continue;
            }
            let key = self.parse_name();
            if let Some(val) = self.parse_obj(depth + 1) {
                map.insert(key, val);
            }
        }
        Some(PdfObj::Dict(map))
    }

    fn parse_number_or_ref(&mut self) -> Option<PdfObj> {
        let word = self.read_regular_word();
        let s = std::str::from_utf8(&word).ok()?;
        if let Ok(int_val) = s.parse::<i64>() {
            if int_val >= 0 {
                let saved = self.pos;
                if let Some(gen_val) = self.parse_uint() {
                    self.skip_ws_and_comments();
                    if self.peek() == Some(&b'R') {
                        let next_pos = self.pos + 1;
                        if next_pos == self.data.len()
                            || is_pdf_ws(self.data[next_pos])
                            || is_pdf_delim(self.data[next_pos])
                        {
                            self.pos = next_pos;
                            if let (Ok(num), Ok(gen_num)) =
                                (u32::try_from(int_val), u16::try_from(gen_val))
                            {
                                return Some(PdfObj::Ref(num, gen_num));
                            }
                        }
                    }
                }
                self.pos = saved;
            }
            return Some(PdfObj::Int(int_val));
        }
        if let Ok(real_val) = s.parse::<f64>() {
            return Some(PdfObj::Real(real_val));
        }
        None
    }

    fn read_regular_word(&mut self) -> Vec<u8> {
        let start = self.pos;
        while self.pos < self.data.len() {
            let b = self.data[self.pos];
            if is_pdf_ws(b) || is_pdf_delim(b) {
                break;
            }
            self.pos += 1;
        }
        self.data[start..self.pos].to_vec()
    }
}

fn is_pdf_ws(b: u8) -> bool {
    matches!(b, 0x00 | 0x09 | 0x0A | 0x0C | 0x0D | 0x20)
}

fn is_pdf_delim(b: u8) -> bool {
    matches!(
        b,
        b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
    )
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn read_be_uint(bytes: &[u8]) -> u64 {
    let mut acc = 0u64;
    for &b in bytes {
        acc = (acc << 8) | (b as u64);
    }
    acc
}

fn find_last_startxref(data: &[u8]) -> Option<usize> {
    let needle = b"startxref";
    if data.len() < needle.len() {
        return None;
    }
    let search_start = data.len().saturating_sub(65_536);
    for i in (search_start..=data.len() - needle.len()).rev() {
        if &data[i..i + needle.len()] == needle {
            let mut p = Parser::new(data, i + needle.len());
            if let Some(off) = p.parse_uint() {
                if let Ok(off_usize) = usize::try_from(off) {
                    return Some(off_usize);
                }
            }
        }
    }
    None
}

fn has_endstream_near(data: &[u8], pos: usize) -> bool {
    let mut p = Parser::new(data, pos);
    p.skip_ws_and_comments();
    p.starts_with(b"endstream")
}

fn find_endstream(data: &[u8], start: usize) -> Option<usize> {
    let needle = b"endstream";
    if start + needle.len() > data.len() {
        return None;
    }
    let mut i = start;
    while i + needle.len() <= data.len() {
        if &data[i..i + needle.len()] == needle {
            let mut end = i;
            if end > start && data[end - 1] == b'\n' {
                end -= 1;
            }
            if end > start && data[end - 1] == b'\r' {
                end -= 1;
            }
            return Some(end);
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::ZlibEncoder;
    use flate2::Compression;
    use std::io::Write;

    fn build_pdf(objects: &[Vec<u8>], info_obj: Option<usize>) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"%PDF-1.4\n");
        let mut offsets = Vec::new();
        for (idx, obj) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n", idx + 1).as_bytes());
            out.extend_from_slice(obj);
            out.extend_from_slice(b"\nendobj\n");
        }
        let xref_off = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
        for off in offsets {
            out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        let info_str = info_obj
            .map(|n| format!(" /Info {n} 0 R"))
            .unwrap_or_default();
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R{info_str} >>\nstartxref\n{xref_off}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        out
    }

    fn zlib_compress(input: &[u8]) -> Vec<u8> {
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
        enc.write_all(input).unwrap();
        enc.finish().unwrap()
    }

    #[test]
    fn extracts_uncompressed_pdf_with_escapes_and_metadata() {
        let stream = b"BT /F1 12 Tf 14 TL 72 720 Td (Hello PDF) Tj T* (Second \\(line\\) \\101) Tj ET";
        let objects = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            [
                format!("<< /Length {} >>\nstream\n", stream.len()).as_bytes(),
                stream,
                b"\nendstream",
            ]
            .concat(),
            b"<< /Title (Report Title) /Author (Ada Lovelace) >>".to_vec(),
        ];

        let pdf = build_pdf(&objects, Some(6));
        let res = extract_pdf(&pdf, 10);
        assert!(res.supported);
        assert_eq!(res.total_pages, 1);
        assert_eq!(res.pages_extracted, 1);
        assert_eq!(res.title.as_deref(), Some("Report Title"));
        assert_eq!(res.author.as_deref(), Some("Ada Lovelace"));
        assert_eq!(res.text, "Hello PDF Second (line) A");
    }

    #[test]
    fn extracts_flatedecode_multipage_tj_and_tounicode_cmap_with_page_limit() {
        let cmap = concat!(
            "/CIDInit /ProcSet findresource begin\n",
            "1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n",
            "2 beginbfchar\n<0001> <0048>\n<0002> <0069>\nendbfchar\n",
            "1 beginbfrange\n<0010> <0012> <0041>\nendbfrange\n",
            "endcmap\n"
        );
        let compressed_cmap = zlib_compress(cmap.as_bytes());

        let page1_stream = b"BT /F1 12 Tf [<00010002> -200 <001000110012>] TJ ET";
        let page1_compressed = zlib_compress(page1_stream);

        let page2_stream = b"BT /F2 12 Tf (Page two text) Tj ET";
        let page2_compressed = zlib_compress(page2_stream);

        let page3_stream = b"BT /F2 12 Tf (Page three omitted) Tj ET";
        let page3_compressed = zlib_compress(page3_stream);

        let objects = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R 4 0 R 5 0 R] /Count 3 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 6 0 R >> >> /Contents 8 0 R >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F2 9 0 R >> >> /Contents 10 0 R >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F2 9 0 R >> >> /Contents 11 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type0 /BaseFont /Custom /ToUnicode 7 0 R >>".to_vec(),
            [
                format!("<< /Filter /FlateDecode /Length {} >>\nstream\n", compressed_cmap.len()).as_bytes(),
                &compressed_cmap,
                b"\nendstream",
            ]
            .concat(),
            [
                format!("<< /Filter /FlateDecode /Length {} >>\nstream\n", page1_compressed.len()).as_bytes(),
                &page1_compressed,
                b"\nendstream",
            ]
            .concat(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            [
                format!("<< /Filter /FlateDecode /Length {} >>\nstream\n", page2_compressed.len()).as_bytes(),
                &page2_compressed,
                b"\nendstream",
            ]
            .concat(),
            [
                format!("<< /Filter /FlateDecode /Length {} >>\nstream\n", page3_compressed.len()).as_bytes(),
                &page3_compressed,
                b"\nendstream",
            ]
            .concat(),
        ];

        let pdf = build_pdf(&objects, None);
        let res = extract_pdf(&pdf, 2);
        assert!(res.supported);
        assert_eq!(res.total_pages, 3);
        assert_eq!(res.pages_extracted, 2);
        assert_eq!(res.text, "Hi ABC\n\n<!-- Page 2 -->\n\nPage two text");
        assert!(!res.text.contains("Page three omitted"));
    }

    #[test]
    fn marks_encrypted_or_non_pdf_as_unsupported() {
        let non_pdf = extract_pdf(b"not a pdf at all", 10);
        assert!(!non_pdf.supported);

        let encrypted = b"%PDF-1.4\n1 0 obj\n<< /Type /Catalog >>\nendobj\ntrailer\n<< /Root 1 0 R /Encrypt << /V 2 >> >>\n%%EOF\n";
        let enc_res = extract_pdf(encrypted, 10);
        assert!(!enc_res.supported);
    }

    #[test]
    fn extracts_form_xobject_bfrange_array_and_quote_operators() {
        let cmap = concat!(
            "1 begincodespacerange\n<00> <FF>\nendcodespacerange\n",
            "1 beginbfrange\n<01> <02> [<00660069> <0066006C>]\nendbfrange\n"
        );
        let form_stream = b"BT /F1 12 Tf <01> Tj (nd ) Tj <02> Tj (ow) ' 0 0 (done) \" ET";
        let page_stream = b"/Fm1 Do";

        let objects = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /Resources << /XObject << /Fm1 4 0 R >> >> /Contents 7 0 R >>".to_vec(),
            [
                format!(
                    "<< /Type /XObject /Subtype /Form /Resources << /Font << /F1 5 0 R >> >> /Length {} >>\nstream\n",
                    form_stream.len()
                )
                .as_bytes(),
                form_stream,
                b"\nendstream",
            ]
            .concat(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Custom /ToUnicode 6 0 R >>".to_vec(),
            [
                format!("<< /Length {} >>\nstream\n", cmap.len()).as_bytes(),
                cmap.as_bytes(),
                b"\nendstream",
            ]
            .concat(),
            [
                format!("<< /Length {} >>\nstream\n", page_stream.len()).as_bytes(),
                page_stream,
                b"\nendstream",
            ]
            .concat(),
        ];

        let pdf = build_pdf(&objects, None);
        let res = extract_pdf(&pdf, 5);
        assert!(res.supported);
        assert_eq!(res.text, "find fl ow done");
    }

    #[test]
    fn extracts_pdf15_xref_stream_with_png_predictor_and_objstm() {
        // Object 1 (Catalog) and Object 2 (Pages) live inside ObjStm (object 4).
        // Object 3 is the Page, Object 5 is the content stream, Object 6 is the XRef stream.
        let obj1 = b"<< /Type /Catalog /Pages 2 0 R >>";
        let obj2 = b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>";
        let header = format!("1 0 2 {} ", obj1.len() + 1);
        let mut objstm_plain = Vec::new();
        objstm_plain.extend_from_slice(header.as_bytes());
        objstm_plain.extend_from_slice(obj1);
        objstm_plain.push(b' ');
        objstm_plain.extend_from_slice(obj2);
        let objstm_compressed = zlib_compress(&objstm_plain);

        let content_stream = b"BT (Compressed XRef Stream Works) Tj ET";

        let mut pdf = b"%PDF-1.5\n".to_vec();
        let off3 = pdf.len();
        pdf.extend_from_slice(
            b"3 0 obj\n<< /Type /Page /Parent 2 0 R /Contents 5 0 R >>\nendobj\n",
        );
        let off4 = pdf.len();
        pdf.extend_from_slice(
            format!(
                "4 0 obj\n<< /Type /ObjStm /N 2 /First {} /Filter /FlateDecode /Length {} >>\nstream\n",
                header.len(),
                objstm_compressed.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(&objstm_compressed);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");
        let off5 = pdf.len();
        pdf.extend_from_slice(
            format!(
                "5 0 obj\n<< /Length {} >>\nstream\n",
                content_stream.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(content_stream);
        pdf.extend_from_slice(b"\nendstream\nendobj\n");

        let off6 = pdf.len();
        // XRef entries for objects 0..7 with W = [1, 2, 1] (4 bytes per row) + PNG Up predictor (filter byte 2)
        let rows: [[u8; 4]; 7] = [
            [0, 0, 0, 0],                                       // 0: free
            [2, 0, 4, 0],                                       // 1: in objstm 4 idx 0
            [2, 0, 4, 1],                                       // 2: in objstm 4 idx 1
            [1, (off3 >> 8) as u8, (off3 & 0xff) as u8, 0],     // 3: direct
            [1, (off4 >> 8) as u8, (off4 & 0xff) as u8, 0],     // 4: direct
            [1, (off5 >> 8) as u8, (off5 & 0xff) as u8, 0],     // 5: direct
            [1, (off6 >> 8) as u8, (off6 & 0xff) as u8, 0],     // 6: direct
        ];
        let mut predicted = Vec::new();
        let mut prev = [0u8; 4];
        for row in rows {
            predicted.push(2); // PNG Up filter
            for i in 0..4 {
                predicted.push(row[i].wrapping_sub(prev[i]));
            }
            prev = row;
        }
        let xref_compressed = zlib_compress(&predicted);
        pdf.extend_from_slice(
            format!(
                concat!(
                    "6 0 obj\n<< /Type /XRef /Size 7 /Root 1 0 R /W [1 2 1] ",
                    "/Filter /FlateDecode /DecodeParms << /Predictor 12 /Columns 4 >> /Length {} >>\nstream\n"
                ),
                xref_compressed.len()
            )
            .as_bytes(),
        );
        pdf.extend_from_slice(&xref_compressed);
        pdf.extend_from_slice(
            format!("\nendstream\nendobj\nstartxref\n{off6}\n%%EOF\n").as_bytes(),
        );

        let res = extract_pdf(&pdf, 10);
        assert!(res.supported);
        assert_eq!(res.total_pages, 1);
        assert_eq!(res.text, "Compressed XRef Stream Works");
    }

    #[test]
    fn mixed_supported_and_unsupported_stream_filters_falls_back() {
        let s1 = b"BT /F1 12 Tf (Page One Readable) Tj ET";
        let s2 = b"\x05dummy\x80";
        let mut obj5 = format!("<< /Length {} >>\nstream\n", s1.len()).into_bytes();
        obj5.extend_from_slice(s1);
        obj5.extend_from_slice(b"\nendstream");
        let mut obj6 = format!("<< /Filter /RunLengthDecode /Length {} >>\nstream\n", s2.len()).into_bytes();
        obj6.extend_from_slice(s2);
        obj6.extend_from_slice(b"\nendstream");
        let pdf = build_pdf(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_vec(),
                b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 7 0 R >> >> /Contents 5 0 R >>".to_vec(),
                b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 7 0 R >> >> /Contents 6 0 R >>".to_vec(),
                obj5,
                obj6,
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            ],
            None,
        );

        let res = extract_pdf(&pdf, 10);
        assert!(!res.supported, "mixed filter PDF must fall back instead of dropping page 2");
        assert_eq!(res.total_pages, 2);
    }

    #[test]
    fn respects_builtin_standard_encoding_and_falls_back_on_symbol_font() {
        let s1 = b"BT /F1 12 Tf (of\\256ce) Tj ET";
        let mut obj4 = format!("<< /Length {} >>\nstream\n", s1.len()).into_bytes();
        obj4.extend_from_slice(s1);
        obj4.extend_from_slice(b"\nendstream");
        let pdf_std = build_pdf(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
                b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
                obj4,
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            ],
            None,
        );
        let res_std = extract_pdf(&pdf_std, 10);
        assert!(res_std.supported);
        assert_eq!(res_std.text, "of\u{FB01}ce");

        let s2 = b"BT /F1 12 Tf (abc) Tj ET";
        let mut obj4_sym = format!("<< /Length {} >>\nstream\n", s2.len()).into_bytes();
        obj4_sym.extend_from_slice(s2);
        obj4_sym.extend_from_slice(b"\nendstream");
        let pdf_sym = build_pdf(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
                b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
                obj4_sym,
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Symbol >>".to_vec(),
            ],
            None,
        );
        let res_sym = extract_pdf(&pdf_sym, 10);
        assert!(!res_sym.supported, "Symbol font without ToUnicode must fall back to unpdf");
    }

    #[test]
    fn restores_font_across_graphics_state_and_falls_back_on_inline_images() {
        let s_qq = b"BT /F1 12 Tf (Office: of\\256ce ) Tj q /F2 12 Tf (Inner: \\256 ) Tj Q (Office: of\\256ce) Tj ET";
        let mut obj4 = format!("<< /Length {} >>\nstream\n", s_qq.len()).into_bytes();
        obj4.extend_from_slice(s_qq);
        obj4.extend_from_slice(b"\nendstream");
        let pdf_qq = build_pdf(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
                b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R /F2 6 0 R >> >> /Contents 4 0 R >>".to_vec(),
                obj4,
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".to_vec(),
            ],
            None,
        );
        let res_qq = extract_pdf(&pdf_qq, 10);
        assert!(res_qq.supported);
        assert_eq!(res_qq.text, "Office: of\u{FB01}ce Inner: \u{00AE} Office: of\u{FB01}ce");

        let s_bi = b"BT /F1 12 Tf (Before) Tj ET BI /W 1 /H 1 /CS /G /BPC 8 ID ( EI BT /F1 12 Tf (After) Tj ET";
        let mut obj4_bi = format!("<< /Length {} >>\nstream\n", s_bi.len()).into_bytes();
        obj4_bi.extend_from_slice(s_bi);
        obj4_bi.extend_from_slice(b"\nendstream");
        let pdf_bi = build_pdf(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
                b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
                obj4_bi,
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            ],
            None,
        );
        let res_bi = extract_pdf(&pdf_bi, 10);
        assert!(!res_bi.supported, "inline-image streams must fall back to unpdf");
    }

    #[test]
    fn preserves_inherited_font_across_form_xobject() {
        let page_stream = b"BT /F1 12 Tf (Before: of\\256ce) Tj ET /Fm1 Do BT (After: of\\256ce) Tj ET";
        let form_stream = b"BT (Form: of\\256ce) Tj ET";
        let mut obj4 = format!("<< /Length {} >>\nstream\n", page_stream.len()).into_bytes();
        obj4.extend_from_slice(page_stream);
        obj4.extend_from_slice(b"\nendstream");
        let mut obj6 = format!(
            "<< /Type /XObject /Subtype /Form /BBox [0 0 100 100] /Length {} >>\nstream\n",
            form_stream.len()
        )
        .into_bytes();
        obj6.extend_from_slice(form_stream);
        obj6.extend_from_slice(b"\nendstream");
        let pdf = build_pdf(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
                concat!(
                    "<< /Type /Page /Parent 2 0 R ",
                    "/Resources << /Font << /F1 5 0 R >> /XObject << /Fm1 6 0 R >> >> ",
                    "/Contents 4 0 R >>"
                )
                .as_bytes()
                .to_vec(),
                obj4,
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
                obj6,
            ],
            None,
        );
        let res = extract_pdf(&pdf, 10);
        assert!(res.supported);
        assert!(res.text.contains("Before: of\u{FB01}ce"));
        assert!(res.text.contains("Form: of\u{FB01}ce"));
        assert!(res.text.contains("After: of\u{FB01}ce"));
    }

    #[test]
    fn preserves_inherited_xobjects_when_outer_form_omits_resources() {
        let page_stream = b"BT /F1 12 Tf (PageText) Tj ET /Outer Do";
        let outer_stream = b"BT (OuterText) Tj ET /Inner Do";
        let inner_stream = b"BT (InnerSentinel) Tj ET";
        let stream_obj = |header: &str, body: &[u8]| {
            let mut v = format!("{header} /Length {} >>\nstream\n", body.len()).into_bytes();
            v.extend_from_slice(body);
            v.extend_from_slice(b"\nendstream");
            v
        };
        let pdf = build_pdf(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
                concat!(
                    "<< /Type /Page /Parent 2 0 R ",
                    "/Resources << /Font << /F1 5 0 R >> /XObject << /Outer 6 0 R /Inner 7 0 R >> >> ",
                    "/Contents 4 0 R >>"
                )
                .as_bytes()
                .to_vec(),
                stream_obj("<<", page_stream),
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
                stream_obj("<< /Type /XObject /Subtype /Form /BBox [0 0 100 100]", outer_stream),
                stream_obj("<< /Type /XObject /Subtype /Form /BBox [0 0 100 100]", inner_stream),
            ],
            None,
        );
        let res = extract_pdf(&pdf, 10);
        assert!(res.supported);
        assert!(res.text.contains("PageText"));
        assert!(res.text.contains("OuterText"));
        assert!(res.text.contains("InnerSentinel"));
    }

    #[test]
    fn decodes_full_macroman_and_falls_back_on_unmapped_differences_glyph() {
        let mac_stream = b"BT /F1 12 Tf (Price: \\33310 Pi: \\271) Tj ET";
        let mut obj4 = format!("<< /Length {} >>\nstream\n", mac_stream.len()).into_bytes();
        obj4.extend_from_slice(mac_stream);
        obj4.extend_from_slice(b"\nendstream");
        let pdf_mac = build_pdf(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
                b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
                obj4,
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /MacRomanEncoding >>".to_vec(),
            ],
            None,
        );
        let res_mac = extract_pdf(&pdf_mac, 10);
        assert!(res_mac.supported);
        // 0xDB (\333) follows ISO 32000-1 Annex D currency (U+00A4);
        // 0xB9 (\271) follows the PDF.js / Mac OS Roman Table 115 addition pi (U+03C0).
        assert_eq!(res_mac.text, "Price: \u{00A4}10 Pi: \u{03C0}");

        let diff_stream = b"BT /F1 12 Tf (Letter: A) Tj ET";
        let mut obj4_diff = format!("<< /Length {} >>\nstream\n", diff_stream.len()).into_bytes();
        obj4_diff.extend_from_slice(diff_stream);
        obj4_diff.extend_from_slice(b"\nendstream");
        let pdf_diff = build_pdf(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
                b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
                obj4_diff,
                concat!(
                    "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica ",
                    "/Encoding << /Type /Encoding /BaseEncoding /WinAnsiEncoding /Differences [65 /Aacute] >> >>"
                )
                .as_bytes()
                .to_vec(),
            ],
            None,
        );
        let res_diff = extract_pdf(&pdf_diff, 10);
        assert!(!res_diff.supported, "unmapped /Differences glyph must trigger unpdf fallback");
    }

    #[test]
    fn bounds_recursive_and_exponential_form_xobject_expansion() {
        let stream_obj = |header: &str, body: &[u8]| {
            let mut v = format!("{header} /Length {} >>\nstream\n", body.len()).into_bytes();
            v.extend_from_slice(body);
            v.extend_from_slice(b"\nendstream");
            v
        };

        // 1. Direct self-recursive Form XObject invoking itself 10 times.
        let self_form = b"/Fm0 Do /Fm0 Do /Fm0 Do /Fm0 Do /Fm0 Do /Fm0 Do /Fm0 Do /Fm0 Do /Fm0 Do /Fm0 Do";
        let pdf_cycle = build_pdf(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
                b"<< /Type /Page /Parent 2 0 R /Resources << /XObject << /Fm0 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
                stream_obj("<<", b"/Fm0 Do"),
                stream_obj("<< /Type /XObject /Subtype /Form /BBox [0 0 10 10]", self_form),
            ],
            None,
        );
        let res_cycle = extract_pdf(&pdf_cycle, 10);
        assert!(!res_cycle.supported, "cyclic Form XObject must bail out immediately");

        // 2. Acyclic 8-level branching-10 DAG (10^7 = 10M leaf paths without invocation budget).
        let mut objs = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            concat!(
                "<< /Type /Page /Parent 2 0 R /Resources << /XObject << ",
                "/L0 5 0 R /L1 6 0 R /L2 7 0 R /L3 8 0 R /L4 9 0 R /L5 10 0 R /L6 11 0 R /L7 12 0 R ",
                ">> >> /Contents 4 0 R >>"
            )
            .as_bytes()
            .to_vec(),
            stream_obj("<<", b"/L0 Do"),
        ];
        for level in 0..7 {
            let body = format!("/L{} Do ", level + 1).repeat(10);
            objs.push(stream_obj("<< /Type /XObject /Subtype /Form /BBox [0 0 10 10]", body.as_bytes()));
        }
        objs.push(stream_obj("<< /Type /XObject /Subtype /Form /BBox [0 0 10 10]", b"BT (x) Tj ET"));
        let pdf_dag = build_pdf(&objs, None);
        let res_dag = extract_pdf(&pdf_dag, 10);
        assert!(!res_dag.supported, "exponential Form XObject DAG must hit budget and fall back");
    }

    #[test]
    fn honors_actual_text_replacements_and_rejects_unmapped_identity_cids() {
        let stream_obj = |body: &[u8]| {
            let mut v = format!("<< /Length {} >>\nstream\n", body.len()).into_bytes();
            v.extend_from_slice(body);
            v.extend_from_slice(b"\nendstream");
            v
        };
        let inline_stream = b"BT /F1 12 Tf /Span << /ActualText (correct replacement) >> BDC (wrong glyphs) Tj EMC ET";
        let pdf_inline = build_pdf(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
                b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
                stream_obj(inline_stream),
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            ],
            None,
        );
        let res_inline = extract_pdf(&pdf_inline, 10);
        assert!(res_inline.supported);
        assert_eq!(res_inline.text, "correct replacement");

        let named_stream = b"BT /F1 12 Tf (Before ) Tj /Span /MC0 BDC (wrong) Tj EMC ( After) Tj ET";
        let pdf_named = build_pdf(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
                concat!(
                    "<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> ",
                    "/Properties << /MC0 << /ActualText (replaced) >> >> >> /Contents 4 0 R >>"
                )
                .as_bytes()
                .to_vec(),
                stream_obj(named_stream),
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            ],
            None,
        );
        let res_named = extract_pdf(&pdf_named, 10);
        assert!(res_named.supported);
        assert_eq!(res_named.text, "Before replaced After");

        // Positioned ActualText span must preserve leading boundary from Td before suppressing internal breaks.
        let pos_stream = concat!(
            "BT /F1 12 Tf (First line) Tj ",
            "/Span << /ActualText (Second line) >> BDC 0 -20 Td (Painted) Tj 0 -20 Td (ignored) Tj EMC ",
            "0 -20 Td (Third line) Tj ET"
        );
        let pdf_pos = build_pdf(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
                b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
                stream_obj(pos_stream.as_bytes()),
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            ],
            None,
        );
        let res_pos = extract_pdf(&pdf_pos, 10);
        assert!(res_pos.supported);
        assert_eq!(res_pos.text, "First line Second line Third line");

        // Leading TJ spacing before first replaced glyph must preserve word boundary, then suppress internal TJ gaps.
        let tj_stream = concat!(
            "BT /F1 12 Tf (First line) Tj ",
            "/Span << /ActualText (Second line) >> BDC [-600 (painted) -600 (ignored)] TJ EMC ET"
        );
        let pdf_tj = build_pdf(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
                b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
                stream_obj(tj_stream.as_bytes()),
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            ],
            None,
        );
        let res_tj = extract_pdf(&pdf_tj, 10);
        assert!(res_tj.supported);
        assert_eq!(res_tj.text, "First line Second line");

        // Cancelling TJ offsets produce zero net displacement; empty () must not consume ActualText early.
        let tj_net_stream = concat!(
            "BT /F1 12 Tf (He) Tj /Span << /ActualText (llo) >> BDC [-600 600 (llo)] TJ EMC ",
            "/Span << /ActualText (World) >> BDC [() -600 (painted)] TJ EMC ET"
        );
        let pdf_tj_net = build_pdf(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
                b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
                stream_obj(tj_net_stream.as_bytes()),
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            ],
            None,
        );
        let res_tj_net = extract_pdf(&pdf_tj_net, 10);
        assert!(res_tj_net.supported);
        assert_eq!(res_tj_net.text, "Hello World");

        // /ExtGState /Font selection via `gs` operator updates current_font.
        let gs_stream = b"BT /GS1 gs (Office: of\\256ce) Tj ET";
        let pdf_gs = build_pdf(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
                concat!(
                    "<< /Type /Page /Parent 2 0 R ",
                    "/Resources << /ExtGState << /GS1 6 0 R >> >> /Contents 4 0 R >>"
                )
                .as_bytes()
                .to_vec(),
                stream_obj(gs_stream),
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
                b"<< /Type /ExtGState /Font [5 0 R 12] >>".to_vec(),
            ],
            None,
        );
        let res_gs = extract_pdf(&pdf_gs, 10);
        assert!(res_gs.supported);
        assert_eq!(res_gs.text, "Office: of\u{FB01}ce");

        // Fontless Form /ExtGState /GS1 must shadow a page /GS1 that sets a different font.
        let form_body = b"BT /F1 12 Tf /GS1 gs (Release \\200) Tj ET";
        let mut form_obj = format!(
            concat!(
                "<< /Type /XObject /Subtype /Form /BBox [0 0 100 100] ",
                "/Resources << /Font << /F1 7 0 R >> /ExtGState << /GS1 8 0 R >> >> /Length {} >>\nstream\n"
            ),
            form_body.len()
        )
        .into_bytes();
        form_obj.extend_from_slice(form_body);
        form_obj.extend_from_slice(b"\nendstream");
        let pdf_gs_shadow = build_pdf(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
                concat!(
                    "<< /Type /Page /Parent 2 0 R ",
                    "/Resources << /ExtGState << /GS1 6 0 R >> /XObject << /Fm1 9 0 R >> >> /Contents 4 0 R >>"
                )
                .as_bytes()
                .to_vec(),
                stream_obj(b"/Fm1 Do"),
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /MacRomanEncoding >>".to_vec(),
                b"<< /Type /ExtGState /Font [5 0 R 12] >>".to_vec(),
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".to_vec(),
                b"<< /Type /ExtGState /ca 0.5 >>".to_vec(),
                form_obj,
            ],
            None,
        );
        let res_gs_shadow = extract_pdf(&pdf_gs_shadow, 10);
        assert!(res_gs_shadow.supported);
        assert_eq!(res_gs_shadow.text, "Release \u{20AC}");

        // Unused ExtGState font referencing an unsupported filter must not poison the page.
        let rle_cmap = b"\x00A\x80";
        let mut rle_obj = format!(
            "<< /Filter /RunLengthDecode /Length {} >>\nstream\n",
            rle_cmap.len()
        )
        .into_bytes();
        rle_obj.extend_from_slice(rle_cmap);
        rle_obj.extend_from_slice(b"\nendstream");
        let pdf_unused_gs = build_pdf(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
                concat!(
                    "<< /Type /Page /Parent 2 0 R ",
                    "/Resources << /Font << /F1 5 0 R >> /ExtGState << /GSUnused 8 0 R >> >> /Contents 4 0 R >>"
                )
                .as_bytes()
                .to_vec(),
                stream_obj(b"BT /F1 12 Tf /Span << /ActualText (Accessible label) >> BDC (Painted label) Tj EMC ET"),
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
                rle_obj,
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Custom /ToUnicode 6 0 R >>".to_vec(),
                b"<< /Type /ExtGState /Font [7 0 R 12] >>".to_vec(),
            ],
            None,
        );
        let res_unused_gs = extract_pdf(&pdf_unused_gs, 10);
        assert!(res_unused_gs.supported);
        assert_eq!(res_unused_gs.text, "Accessible label");

        // Direct font dict with indirect compressed ToUnicode stream selected 3x must inflate CMap only once.
        let cmap = concat!(
            "1 begincodespacerange\n<00> <FF>\nendcodespacerange\n",
            "1 beginbfchar\n<01> <0058>\nendbfchar\n"
        );
        let cmap_z = zlib_compress(cmap.as_bytes());
        let mut cmap_obj = format!(
            "<< /Filter /FlateDecode /Length {} >>\nstream\n",
            cmap_z.len()
        )
        .into_bytes();
        cmap_obj.extend_from_slice(&cmap_z);
        cmap_obj.extend_from_slice(b"\nendstream");
        let pdf_direct_font = build_pdf(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
                concat!(
                    "<< /Type /Page /Parent 2 0 R /Resources << /Font << ",
                    "/F1 << /Type /Font /Subtype /Type1 /BaseFont /Custom /ToUnicode 5 0 R >> ",
                    ">> >> /Contents 4 0 R >>"
                )
                .as_bytes()
                .to_vec(),
                stream_obj(b"BT /F1 12 Tf <01> Tj /F1 12 Tf <01> Tj /F1 12 Tf <01> Tj ET"),
                cmap_obj,
            ],
            None,
        );
        let mut doc = PdfDoc::new(&pdf_direct_font, 0);
        doc.load_xref_and_trailer();
        let page_obj = doc.resolve(&PdfObj::Ref(3, 0), 0).unwrap();
        let page_dict = page_obj.as_dict().cloned().unwrap();
        let res = page_dict.get(b"Resources".as_slice()).cloned().and_then(|r| doc.resolve(&r, 0));
        let fonts = doc.load_resource_subdict(res.as_ref(), b"Font", false);
        let empty = HashMap::new();
        let bytes = doc.collect_content_streams(page_dict.get(b"Contents".as_slice()).unwrap());
        let mut active = Vec::new();
        let out = doc.interpret_content_stream(
            &bytes,
            &ScopeMap::root(&fonts),
            &ScopeMap::root(&empty),
            &ScopeMap::root(&empty),
            &ScopeMap::root(&empty),
            0,
            None,
            IDENTITY_MATRIX,
            &mut active,
        );
        assert_eq!(out.trim(), "XXX");
        assert_eq!(doc.tounicode_cache.len(), 1);
        assert_eq!(doc.total_decompressed, cmap.len());
        // Verify cache shares the exact Arc<ToUnicodeCMap> and evicts beyond its bound.
        let f1 = doc.resolve_font_ref(fonts.get(b"F1".as_slice()).unwrap()).unwrap();
        let cached_cmap = doc.tounicode_cache.get(&5).unwrap();
        assert!(Arc::ptr_eq(f1.to_unicode.as_ref().unwrap(), &cached_cmap));
        let mut bounded = BoundedCache::new(2, 10);
        bounded.insert(1u32, Arc::new(ToUnicodeCMap::default()), 4);
        bounded.insert(2u32, Arc::new(ToUnicodeCMap::default()), 4);
        assert!(bounded.get(&1).is_some()); // 1 is now MRU; 2 is LRU
        bounded.insert(3u32, Arc::new(ToUnicodeCMap::default()), 4);
        assert_eq!(bounded.len(), 2);
        assert!(bounded.get(&2).is_none());
        assert!(bounded.get(&1).is_some());
        assert!(bounded.get(&3).is_some());

        // Self-referential and cyclic indirect stream /Length must not stack-overflow.
        let pdf_self_len = build_pdf(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
                b"<< /Type /Page /Parent 2 0 R /Contents 4 0 R >>".to_vec(),
                b"<< /Length 4 0 R >>\nstream\nBT (Hi) Tj ET\nendstream".to_vec(),
            ],
            None,
        );
        assert!(!extract_pdf(&pdf_self_len, 10).supported, "self-referential /Length must fall back");

        let pdf_cycle_len = build_pdf(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
                b"<< /Type /Page /Parent 2 0 R /Contents 4 0 R >>".to_vec(),
                b"<< /Length 5 0 R >>\nstream\nBT (Hi) Tj ET\nendstream".to_vec(),
                b"<< /Length 4 0 R >>\nstream\n12\nendstream".to_vec(),
            ],
            None,
        );
        assert!(!extract_pdf(&pdf_cycle_len, 10).supported, "cyclic /Length must fall back");

        // Deeply nested page-tree branch reaching MAX_RECURSION must trigger fallback instead of dropping pages.
        let mut deep_objs = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R 6 0 R] /Count 2 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
            stream_obj(b"BT /F1 12 Tf (First page) Tj ET"),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        ];
        // Chain of 65 intermediate /Pages nodes (objs 6..=70), leaf /Page at obj 71, stream at obj 72.
        for idx in 0..65usize {
            let obj_num = 6 + idx;
            let parent = if idx == 0 { 2 } else { obj_num - 1 };
            let child = obj_num + 1;
            deep_objs.push(
                format!("<< /Type /Pages /Parent {parent} 0 R /Kids [{child} 0 R] /Count 1 >>").into_bytes(),
            );
        }
        deep_objs.push(
            b"<< /Type /Page /Parent 70 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 72 0 R >>".to_vec(),
        );
        deep_objs.push(stream_obj(b"BT /F1 12 Tf (Deep page) Tj ET"));
        let pdf_deep = build_pdf(&deep_objs, None);
        assert!(!extract_pdf(&pdf_deep, 10).supported, "deep page-tree cutoff must fall back to unpdf");

        // Deliberate empty ActualText suppression must stay supported=true with empty text.
        let empty_stream = b"BT /F1 12 Tf /Span << /ActualText () >> BDC (Painted label) Tj EMC ET";
        let pdf_empty = build_pdf(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
                b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
                stream_obj(empty_stream),
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            ],
            None,
        );
        let res_empty = extract_pdf(&pdf_empty, 10);
        assert!(res_empty.supported);
        assert_eq!(res_empty.text, "");

        // Type0 Identity-H without ToUnicode carries CIDs (e.g. GIDs 43,72,79,79,82), not Unicode.
        let cid_stream = b"BT /F1 12 Tf <002B0048004F004F0052> Tj ET";
        let pdf_cid = build_pdf(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
                b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>".to_vec(),
                stream_obj(cid_stream),
                b"<< /Type /Font /Subtype /Type0 /BaseFont /DejaVuSans /Encoding /Identity-H >>".to_vec(),
            ],
            None,
        );
        assert!(!extract_pdf(&pdf_cid, 10).supported, "Identity-H Type0 without ToUnicode must fall back");

        // Same-baseline glyph positioning via Tm or Td without glyph width metrics must fall back.
        let make_courier_pdf = |content: &[u8]| {
            build_pdf(
                &[
                    b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                    b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
                    b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>"
                        .to_vec(),
                    stream_obj(content),
                    b"<< /Type /Font /Subtype /Type1 /BaseFont /Courier >>".to_vec(),
                ],
                None,
            )
        };
        let tm_glyphs = make_courier_pdf(concat!(
            "BT /F1 12 Tf ",
            "1 0 0 1 72 700 Tm (H) Tj 1 0 0 1 79.2 700 Tm (E) Tj ",
            "1 0 0 1 86.4 700 Tm (L) Tj 1 0 0 1 93.6 700 Tm (L) Tj ",
            "1 0 0 1 100.8 700 Tm (O) Tj ET"
        ).as_bytes());
        assert!(!extract_pdf(&tm_glyphs, 10).supported, "same-baseline Tm glyphs must not split into H E L L O");

        let td_glyphs = make_courier_pdf(
            b"BT /F1 12 Tf 72 700 Td (H) Tj 7.2 0 Td (E) Tj 7.2 0 Td (L) Tj ET",
        );
        assert!(!extract_pdf(&td_glyphs, 10).supported, "same-baseline Td glyphs must fall back");

        let bt_split = make_courier_pdf(
            b"BT /F1 12 Tf 1 0 0 1 72 700 Tm (H) Tj ET BT /F1 12 Tf 1 0 0 1 79.2 700 Tm (E) Tj ET",
        );
        assert!(!extract_pdf(&bt_split, 10).supported, "same-baseline BT/ET split must fall back");

        let tm_multiline = make_courier_pdf(concat!(
            "BT /F1 12 Tf 1 0 0 1 72 720 Tm (Hello ) Tj 1 0 0 1 115 720 Tm (world) Tj ",
            "1 0 0 1 72 700 Tm (Second line) Tj ET"
        ).as_bytes());
        let res_multi = extract_pdf(&tm_multiline, 10);
        assert!(res_multi.supported);
        assert_eq!(res_multi.text, "Hello world Second line");

        // ReportLab-style rows using Tm Y=0 under distinct q/cm/Q page translations must stay supported.
        let cm_rows = make_courier_pdf(concat!(
            "q 1 0 0 1 72 735 cm BT /F1 12 Tf 1 0 0 1 0 0 Tm (Header) Tj ET Q\n",
            "q 1 0 0 1 72 705 cm BT /F1 12 Tf 1 0 0 1 0 0 Tm ",
            "/Span << /ActualText (Accessible delivery address) >> BDC (Delivery address) Tj EMC ET Q\n",
            "q 1 0 0 1 72 675 cm BT /F1 12 Tf 1 0 0 1 0 0 Tm (Footer) Tj ET Q"
        ).as_bytes());
        let res_cm_rows = extract_pdf(&cm_rows, 10);
        assert!(res_cm_rows.supported);
        assert_eq!(res_cm_rows.text, "Header Accessible delivery address Footer");

        let cm_same_baseline = make_courier_pdf(concat!(
            "q 1 0 0 1 72 735 cm BT /F1 12 Tf 1 0 0 1 0 0 Tm (H) Tj ET Q\n",
            "q 1 0 0 1 79.2 735 cm BT /F1 12 Tf 1 0 0 1 0 0 Tm (E) Tj ET Q"
        ).as_bytes());
        assert!(
            !extract_pdf(&cm_same_baseline, 10).supported,
            "same page-Y cm-translated glyphs must still fall back"
        );

        // ReportLab chart with horizontal tagged heading + 90-deg rotated Y-axis label must stay supported.
        let cm_chart = make_courier_pdf(concat!(
            "q 1 0 0 1 72 735 cm BT /F1 12 Tf 1 0 0 1 0 0 Tm ",
            "/Span << /ActualText (Accessible quarterly chart) >> BDC (Quarterly chart) Tj EMC ET Q\n",
            "q 0 1 -1 0 40 300 cm BT /F1 12 Tf 1 0 0 1 0 0 Tm (Revenue USD) Tj ET Q\n",
            "q 0 1 -1 0 60 300 cm BT /F1 12 Tf 1 0 0 1 0 0 Tm (Secondary axis) Tj ET Q"
        ).as_bytes());
        let res_chart = extract_pdf(&cm_chart, 10);
        assert!(res_chart.supported);
        assert_eq!(res_chart.text, "Accessible quarterly chart Revenue USD Secondary axis");

        // Repeated unfiltered stream references in /Contents exceeding MAX_CONTENT_BYTES must fall back.
        let big_chunk = format!(
            "BT /F1 12 Tf (A) Tj ET\n% {}\n",
            "x".repeat(512 * 1024)
        );
        let refs = vec!["4 0 R"; 70].join(" ");
        let pdf_repeat_contents = build_pdf(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
                format!(
                    "<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents [{refs}] >>"
                )
                .into_bytes(),
                stream_obj(big_chunk.as_bytes()),
                b"<< /Type /Font /Subtype /Type1 /BaseFont /Courier >>".to_vec(),
            ],
            None,
        );
        assert!(
            !extract_pdf(&pdf_repeat_contents, 10).supported,
            "oversized combined /Contents array must fall back without OOM"
        );

        // bfrange mapping 32,768 codes to a long Unicode sequence must trip expanded CMap byte budget.
        let long_hex = "0041".repeat(2048);
        let bomb_cmap = format!(
            "1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n1 beginbfrange\n<0000> <7FFF> <{long_hex}>\nendbfrange\n"
        );
        let pdf_cmap_bomb = build_pdf(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
                b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>"
                    .to_vec(),
                stream_obj(b"BT /F1 12 Tf <0001> Tj ET"),
                b"<< /Type /Font /Subtype /Type0 /BaseFont /Custom /ToUnicode 6 0 R >>".to_vec(),
                stream_obj(bomb_cmap.as_bytes()),
            ],
            None,
        );
        assert!(
            !extract_pdf(&pdf_cmap_bomb, 10).supported,
            "oversized expanded ToUnicode bfrange must fall back without allocating 100+ MiB"
        );

        // Large compressed ToUnicode stream (> MAX_CMAP_STREAM_BYTES) must abort during decompression.
        let mut huge_bfchar = String::from("1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n");
        let block = "100 beginbfchar\n".to_string() + &"<0001> <0041>\n".repeat(100) + "endbfchar\n";
        while huge_bfchar.len() < 5 * 1024 * 1024 {
            huge_bfchar.push_str(&block);
        }
        let huge_z = zlib_compress(huge_bfchar.as_bytes());
        let mut huge_obj = format!(
            "<< /Filter /FlateDecode /Length {} >>\nstream\n",
            huge_z.len()
        )
        .into_bytes();
        huge_obj.extend_from_slice(&huge_z);
        huge_obj.extend_from_slice(b"\nendstream");
        let pdf_huge_cmap = build_pdf(
            &[
                b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
                b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
                b"<< /Type /Page /Parent 2 0 R /Resources << /Font << /F1 5 0 R >> >> /Contents 4 0 R >>"
                    .to_vec(),
                stream_obj(b"BT /F1 12 Tf <0001> Tj ET"),
                b"<< /Type /Font /Subtype /Type0 /BaseFont /Custom /ToUnicode 6 0 R >>".to_vec(),
                huge_obj,
            ],
            None,
        );
        assert!(
            !extract_pdf(&pdf_huge_cmap, 10).supported,
            "oversized compressed ToUnicode stream must be rejected before materializing tokens"
        );
    }
}
