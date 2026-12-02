use memchr::memchr;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use url::Url;

const MAX_HTML_BYTES: usize = 16 * 1024 * 1024;
const MAX_NODES: usize = 250_000;
const MAX_DEPTH: usize = 256;
const MAX_DECLARED_LINKS: usize = 20;
const MAX_DECLARED_URL_LENGTH: usize = 4096;
const MIN_USEFUL_CONTENT: usize = 500;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DeclaredWebLink {
    pub url: String,
    pub relations: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub r#type: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HtmlExtractResult {
    pub title: String,
    pub content: String,
    pub declared_links: Vec<DeclaredWebLink>,
    pub useful: bool,
}

#[derive(Debug)]
enum NodeKind {
    Document,
    Element {
        tag: String,
        attrs: Vec<(String, String)>,
    },
    Text(String),
}

#[derive(Debug)]
struct Node {
    kind: NodeKind,
    parent: Option<usize>,
    children: Vec<usize>,
}

struct Dom {
    nodes: Vec<Node>,
    truncated: bool,
}

impl Dom {
    fn new() -> Self {
        Self {
            nodes: vec![Node {
                kind: NodeKind::Document,
                parent: None,
                children: Vec::new(),
            }],
            truncated: false,
        }
    }

    fn push_child(&mut self, parent: usize, kind: NodeKind) -> Option<usize> {
        if self.nodes.len() >= MAX_NODES {
            self.truncated = true;
            return None;
        }
        let id = self.nodes.len();
        self.nodes.push(Node {
            kind,
            parent: Some(parent),
            children: Vec::new(),
        });
        self.nodes[parent].children.push(id);
        Some(id)
    }

    fn tag(&self, id: usize) -> Option<&str> {
        match &self.nodes[id].kind {
            NodeKind::Element { tag, .. } => Some(tag.as_str()),
            _ => None,
        }
    }

    fn attr(&self, id: usize, name: &str) -> Option<&str> {
        match &self.nodes[id].kind {
            NodeKind::Element { attrs, .. } => attrs
                .iter()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.as_str()),
            _ => None,
        }
    }

    fn has_attr(&self, id: usize, name: &str) -> bool {
        self.attr(id, name).is_some()
    }
}

pub fn extract_html(html: &str, base_url: &str, link_header: Option<&str>) -> HtmlExtractResult {
    let trimmed_html = html.strip_prefix('\u{feff}').unwrap_or(html);
    let bounded_html = truncate_utf8(trimmed_html, MAX_HTML_BYTES);
    let input_truncated = bounded_html.len() < trimmed_html.len();

    let dom = parse_html(bounded_html);
    let parsed_base = Url::parse(base_url).ok();

    let document_base_str = find_base_href(&dom)
        .and_then(|href| resolve_http_url(href, base_url))
        .unwrap_or_else(|| base_url.to_string());
    let document_base = Url::parse(&document_base_str).ok().or(parsed_base);

    let declared_links = discover_declared_links(&dom, link_header, base_url, &document_base_str);
    let doc_title = extract_document_title(&dom);

    if dom.truncated || input_truncated {
        return HtmlExtractResult {
            title: doc_title,
            content: String::new(),
            declared_links,
            useful: false,
        };
    }

    let root = select_main_root(&dom);
    let mut rendered = String::new();
    let mut ctx = RenderCtx {
        dom: &dom,
        base_url: document_base.as_ref(),
        selected_root: root,
        depth_exceeded: false,
        table_overflow: false,
    };
    ctx.render_block_children(root, &mut rendered, 0, 0);

    let content = normalize_markdown(&rendered);
    let title = if !doc_title.is_empty() {
        doc_title
    } else {
        extract_first_heading(&dom, root)
            .or_else(|| extract_heading_from_markdown(&content))
            .unwrap_or_default()
    };

    let utf16_len = content.encode_utf16().count();
    let useful = !ctx.depth_exceeded
        && !ctx.table_overflow
        && utf16_len >= MIN_USEFUL_CONTENT
        && !is_placeholder_content(&content);

    HtmlExtractResult {
        title,
        content,
        declared_links,
        useful,
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn is_placeholder_content(content: &str) -> bool {
    let t = content.trim();
    t.is_empty()
        || (t.len() < 600
            && (t.starts_with("Loading...") || t.starts_with("Please enable JavaScript")))
}

// ---------------------------------------------------------------------------
// HTML Tokenizer & Arena DOM Builder
// ---------------------------------------------------------------------------

fn is_void_tag(tag: &str) -> bool {
    matches!(
        tag,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

fn is_skip_raw_tag(tag: &str) -> bool {
    matches!(
        tag,
        "script" | "style" | "noscript" | "textarea" | "iframe" | "noembed" | "noframes" | "xmp"
    )
}

fn is_p_closing_tag(tag: &str) -> bool {
    matches!(
        tag,
        "address"
            | "article"
            | "aside"
            | "blockquote"
            | "details"
            | "dialog"
            | "dd"
            | "div"
            | "dl"
            | "dt"
            | "fieldset"
            | "figcaption"
            | "figure"
            | "footer"
            | "form"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
            | "header"
            | "hr"
            | "li"
            | "main"
            | "nav"
            | "ol"
            | "p"
            | "pre"
            | "section"
            | "table"
            | "ul"
    )
}

fn parse_html(input: &str) -> Dom {
    let mut dom = Dom::new();
    let mut stack: Vec<usize> = vec![0];
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;

    while pos < len {
        let Some(rel) = memchr(b'<', &bytes[pos..]) else {
            let text = decode_entities(&input[pos..]);
            if !text.is_empty() {
                let parent = *stack.last().unwrap_or(&0);
                let _ = dom.push_child(parent, NodeKind::Text(text));
            }
            break;
        };

        if rel > 0 {
            let text = decode_entities(&input[pos..pos + rel]);
            if !text.is_empty() {
                let parent = *stack.last().unwrap_or(&0);
                let _ = dom.push_child(parent, NodeKind::Text(text));
            }
            pos += rel;
        }

        // Now bytes[pos] == b'<'
        if pos + 1 >= len {
            let parent = *stack.last().unwrap_or(&0);
            let _ = dom.push_child(parent, NodeKind::Text("<".to_string()));
            break;
        }

        let next = bytes[pos + 1];

        // Comment or declaration: <!-- ... -->, <![CDATA[ ... ]]>, <!DOCTYPE ...>
        if next == b'!' {
            if bytes[pos..].starts_with(b"<!--") {
                if let Some(end_rel) = find_bytes(&bytes[pos + 4..], b"-->") {
                    pos = pos + 4 + end_rel + 3;
                } else {
                    break;
                }
                continue;
            }
            if bytes[pos..].starts_with(b"<![CDATA[") {
                if let Some(end_rel) = find_bytes(&bytes[pos + 9..], b"]]>") {
                    let cdata = &input[pos + 9..pos + 9 + end_rel];
                    if !cdata.is_empty() {
                        let parent = *stack.last().unwrap_or(&0);
                        let _ = dom.push_child(parent, NodeKind::Text(cdata.to_string()));
                    }
                    pos = pos + 9 + end_rel + 3;
                } else {
                    break;
                }
                continue;
            }
            if let Some(gt) = memchr(b'>', &bytes[pos + 2..]) {
                pos = pos + 2 + gt + 1;
            } else {
                break;
            }
            continue;
        }

        // Processing instruction <? ... ?>
        if next == b'?' {
            if let Some(gt) = memchr(b'>', &bytes[pos + 2..]) {
                pos = pos + 2 + gt + 1;
            } else {
                break;
            }
            continue;
        }

        // Closing tag </tag>
        if next == b'/' {
            let name_start = pos + 2;
            let mut i = name_start;
            while i < len && is_tag_name_byte(bytes[i]) {
                i += 1;
            }
            let tag = input[name_start..i].to_ascii_lowercase();
            pos = match memchr(b'>', &bytes[i..]) {
                Some(gt) => i + gt + 1,
                None => len,
            };
            if !tag.is_empty() {
                pop_matching_tag(&dom, &mut stack, &tag);
            }
            continue;
        }

        // Not a valid start tag? Emit literal '<'
        if !next.is_ascii_alphabetic() {
            let parent = *stack.last().unwrap_or(&0);
            let _ = dom.push_child(parent, NodeKind::Text("<".to_string()));
            pos += 1;
            continue;
        }

        // Parse start tag name
        let name_start = pos + 1;
        let mut i = name_start;
        while i < len && is_tag_name_byte(bytes[i]) {
            i += 1;
        }
        let tag = input[name_start..i].to_ascii_lowercase();

        // Parse attributes until '>' or '/>'
        let mut attrs: Vec<(String, String)> = Vec::new();
        let mut self_closing = false;
        while i < len {
            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= len {
                break;
            }
            if bytes[i] == b'>' {
                i += 1;
                break;
            }
            if bytes[i] == b'/' {
                if i + 1 < len && bytes[i + 1] == b'>' {
                    self_closing = true;
                    i += 2;
                    break;
                }
                i += 1;
                continue;
            }

            // Attribute name
            let attr_start = i;
            while i < len
                && !bytes[i].is_ascii_whitespace()
                && bytes[i] != b'='
                && bytes[i] != b'>'
                && bytes[i] != b'/'
            {
                i += 1;
            }
            if i == attr_start {
                i += 1;
                continue;
            }
            let attr_name = input[attr_start..i].to_ascii_lowercase();

            while i < len && bytes[i].is_ascii_whitespace() {
                i += 1;
            }

            let attr_val = if i < len && bytes[i] == b'=' {
                i += 1;
                while i < len && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                if i < len && (bytes[i] == b'"' || bytes[i] == b'\'') {
                    let quote = bytes[i];
                    i += 1;
                    let val_start = i;
                    if let Some(q_rel) = memchr(quote, &bytes[i..]) {
                        let raw_val = &input[val_start..i + q_rel];
                        i = i + q_rel + 1;
                        decode_entities_attr(raw_val)
                    } else {
                        let raw_val = &input[val_start..];
                        i = len;
                        decode_entities_attr(raw_val)
                    }
                } else {
                    let val_start = i;
                    while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                        i += 1;
                    }
                    decode_entities_attr(&input[val_start..i])
                }
            } else {
                String::new()
            };

            if attrs.len() < 64 {
                attrs.push((attr_name, attr_val));
            }
        }
        pos = i;

        // Raw-text skip tags: script, style, noscript, template, etc.
        if is_skip_raw_tag(&tag) {
            if !self_closing {
                pos = skip_until_end_tag(bytes, pos, tag.as_bytes());
            }
            continue;
        }

        // Skip <svg> and <template> completely while tracking nested subtrees
        if tag == "svg" || tag == "template" {
            if tag == "template" || !self_closing {
                pos = skip_nested_tag(bytes, pos, tag.as_bytes());
            }
            continue;
        }

        // Capture <title> raw text cleanly
        if tag == "title" {
            let parent = *stack.last().unwrap_or(&0);
            if let Some(node_id) = dom.push_child(
                parent,
                NodeKind::Element {
                    tag: tag.clone(),
                    attrs,
                },
            ) {
                if !self_closing {
                    let content_start = pos;
                    let end_pos = skip_until_end_tag(bytes, pos, b"title");
                    let raw_inner = extract_before_closing_tag(input, content_start, end_pos, b"title");
                    let decoded = decode_entities(raw_inner);
                    if !decoded.is_empty() {
                        let _ = dom.push_child(node_id, NodeKind::Text(decoded));
                    }
                    pos = end_pos;
                }
            } else if !self_closing {
                pos = skip_until_end_tag(bytes, pos, b"title");
            }
            continue;
        }

        // Apply implicit HTML5 closing rules for common unclosed tags
        apply_implicit_closes(&dom, &mut stack, &tag);

        let parent = *stack.last().unwrap_or(&0);
        let void = self_closing || is_void_tag(&tag);
        // Reserve top 32 stack slots for semantic structures (article/pre/code/list/table)
        // when adversarial or deeply nested div/span wrappers exceed depth budget.
        let is_generic_wrapper = matches!(tag.as_str(), "div" | "span");
        let max_stack = if is_generic_wrapper {
            MAX_DEPTH.saturating_sub(32)
        } else {
            MAX_DEPTH
        };
        if let Some(node_id) = dom.push_child(
            parent,
            NodeKind::Element {
                tag,
                attrs,
            },
        ) {
            if !void && stack.len() < max_stack {
                stack.push(node_id);
            }
        }
    }

    dom
}

fn is_tag_name_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b':' || b == b'_'
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    let first = needle[0];
    let mut offset = 0;
    while offset + needle.len() <= haystack.len() {
        let rel = memchr(first, &haystack[offset..])?;
        let idx = offset + rel;
        if idx + needle.len() > haystack.len() {
            return None;
        }
        if &haystack[idx..idx + needle.len()] == needle {
            return Some(idx);
        }
        offset = idx + 1;
    }
    None
}

fn skip_until_end_tag(bytes: &[u8], mut pos: usize, tag: &[u8]) -> usize {
    let len = bytes.len();
    while pos < len {
        let Some(rel) = memchr(b'<', &bytes[pos..]) else {
            return len;
        };
        let lt = pos + rel;
        if lt + 2 + tag.len() <= len && bytes[lt + 1] == b'/' {
            let candidate = &bytes[lt + 2..lt + 2 + tag.len()];
            if candidate.eq_ignore_ascii_case(tag) {
                let after = lt + 2 + tag.len();
                if after == len
                    || bytes[after] == b'>'
                    || bytes[after].is_ascii_whitespace()
                    || bytes[after] == b'/'
                {
                    return match memchr(b'>', &bytes[after..]) {
                        Some(gt) => after + gt + 1,
                        None => len,
                    };
                }
            }
        }
        pos = lt + 1;
    }
    len
}

fn extract_before_closing_tag<'a>(
    input: &'a str,
    start: usize,
    end_pos: usize,
    tag: &[u8],
) -> &'a str {
    let slice = &input.as_bytes()[start..end_pos];
    let mut pos = 0;
    while pos < slice.len() {
        let Some(rel) = memchr(b'<', &slice[pos..]) else {
            break;
        };
        let lt = pos + rel;
        if lt + 2 + tag.len() <= slice.len()
            && slice[lt + 1] == b'/'
            && slice[lt + 2..lt + 2 + tag.len()].eq_ignore_ascii_case(tag)
        {
            return &input[start..start + lt];
        }
        pos = lt + 1;
    }
    &input[start..end_pos]
}

fn skip_nested_tag(bytes: &[u8], mut pos: usize, tag: &[u8]) -> usize {
    let len = bytes.len();
    let mut depth = 1usize;
    let is_template = tag.eq_ignore_ascii_case(b"template");
    while pos < len && depth > 0 {
        let Some(rel) = memchr(b'<', &bytes[pos..]) else {
            return len;
        };
        let lt = pos + rel;
        if lt + 1 >= len {
            return len;
        }
        // Skip HTML comments inside nested subtrees so commented tags cannot break nesting.
        if bytes[lt..].starts_with(b"<!--") {
            pos = match find_bytes(&bytes[lt + 4..], b"-->") {
                Some(end) => lt + 4 + end + 3,
                None => len,
            };
            continue;
        }
        if bytes[lt + 1] == b'/' {
            if lt + 2 + tag.len() <= len
                && bytes[lt + 2..lt + 2 + tag.len()].eq_ignore_ascii_case(tag)
            {
                let after = lt + 2 + tag.len();
                if after == len || bytes[after] == b'>' || bytes[after].is_ascii_whitespace() {
                    depth -= 1;
                    pos = match memchr(b'>', &bytes[after..]) {
                        Some(gt) => after + gt + 1,
                        None => len,
                    };
                    continue;
                }
            }
        } else if is_template {
            // Skip raw-text <script>/<style> blocks inside <template> so string literals don't close it.
            let mut skipped_raw = false;
            for raw_tag in [b"script".as_slice(), b"style".as_slice()] {
                if lt + 1 + raw_tag.len() <= len
                    && bytes[lt + 1..lt + 1 + raw_tag.len()].eq_ignore_ascii_case(raw_tag)
                {
                    let after = lt + 1 + raw_tag.len();
                    if after < len
                        && (bytes[after] == b'>'
                            || bytes[after].is_ascii_whitespace()
                            || bytes[after] == b'/')
                    {
                        let end = find_tag_close(bytes, after);
                        pos = if end < len {
                            skip_until_end_tag(bytes, end + 1, raw_tag)
                        } else {
                            len
                        };
                        skipped_raw = true;
                        break;
                    }
                }
            }
            if skipped_raw {
                continue;
            }
        }
        if lt + 1 + tag.len() <= len
            && bytes[lt + 1..lt + 1 + tag.len()].eq_ignore_ascii_case(tag)
        {
            let after = lt + 1 + tag.len();
            if after < len
                && (bytes[after] == b'>'
                    || bytes[after].is_ascii_whitespace()
                    || bytes[after] == b'/')
            {
                let end = find_tag_close(bytes, after);
                if end < len {
                    let self_close = !is_template && end > after && bytes[end - 1] == b'/';
                    if !self_close {
                        depth += 1;
                    }
                    pos = end + 1;
                    continue;
                } else {
                    return len;
                }
            }
        }
        pos = lt + 1;
    }
    pos
}

fn find_tag_close(bytes: &[u8], mut i: usize) -> usize {
    let len = bytes.len();
    let mut quote: u8 = 0;
    while i < len {
        let b = bytes[i];
        if quote != 0 {
            if b == quote {
                quote = 0;
            }
        } else if b == b'"' || b == b'\'' {
            quote = b;
        } else if b == b'>' {
            return i;
        }
        i += 1;
    }
    len
}

fn apply_implicit_closes(dom: &Dom, stack: &mut Vec<usize>, new_tag: &str) {
    if is_p_closing_tag(new_tag) {
        if let Some(&top) = stack.last() {
            if dom.tag(top) == Some("p") {
                stack.pop();
            }
        }
    }
    match new_tag {
        "li" => pop_until_barrier(dom, stack, &["li"], &["ul", "ol", "menu"]),
        "dt" | "dd" => pop_until_barrier(dom, stack, &["dt", "dd"], &["dl"]),
        "td" | "th" => pop_until_barrier(dom, stack, &["td", "th"], &["tr", "table"]),
        "tr" => pop_until_barrier(
            dom,
            stack,
            &["tr", "td", "th", "caption", "colgroup"],
            &["thead", "tbody", "tfoot", "table"],
        ),
        "thead" | "tbody" | "tfoot" => {
            pop_until_barrier(
                dom,
                stack,
                &["thead", "tbody", "tfoot", "tr", "td", "th", "caption", "colgroup"],
                &["table"],
            );
        }
        "body" => pop_matching_tag(dom, stack, "head"),
        _ => {}
    }
}

fn pop_until_barrier(dom: &Dom, stack: &mut Vec<usize>, close_tags: &[&str], barriers: &[&str]) {
    let mut cut = None;
    for idx in (1..stack.len()).rev() {
        let Some(tag) = dom.tag(stack[idx]) else {
            break;
        };
        if barriers.contains(&tag) {
            break;
        }
        if close_tags.contains(&tag) {
            cut = Some(idx);
        }
    }
    if let Some(idx) = cut {
        stack.truncate(idx);
    }
}

fn pop_matching_tag(dom: &Dom, stack: &mut Vec<usize>, tag: &str) {
    let min_idx = stack.len().saturating_sub(64).max(1);
    for idx in (min_idx..stack.len()).rev() {
        if dom.tag(stack[idx]) == Some(tag) {
            stack.truncate(idx);
            return;
        }
    }
}

// ---------------------------------------------------------------------------
// HTML Entity Decoder
// ---------------------------------------------------------------------------

pub fn decode_entities(input: &str) -> String {
    decode_entities_with_mode(input, false)
}

fn decode_entities_attr(input: &str) -> String {
    decode_entities_with_mode(input, true)
}

fn decode_entities_with_mode(input: &str, in_attribute: bool) -> String {
    if !input.contains('&') {
        return input.to_string();
    }
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut pos = 0;

    while pos < len {
        let Some(rel) = memchr(b'&', &bytes[pos..]) else {
            out.push_str(&input[pos..]);
            break;
        };
        out.push_str(&input[pos..pos + rel]);
        let amp = pos + rel;

        // 1. Numeric character reference: &#... or &#x... (semicolon optional per HTML5)
        if amp + 1 < len && bytes[amp + 1] == b'#' {
            let (is_hex, digit_start) =
                if amp + 2 < len && matches!(bytes[amp + 2], b'x' | b'X') {
                    (true, amp + 3)
                } else {
                    (false, amp + 2)
                };
            let mut idx = digit_start;
            let mut code: u32 = 0;
            while idx < len {
                let b = bytes[idx];
                let digit = if is_hex {
                    match b {
                        b'0'..=b'9' => Some((b - b'0') as u32),
                        b'a'..=b'f' => Some((b - b'a' + 10) as u32),
                        b'A'..=b'F' => Some((b - b'A' + 10) as u32),
                        _ => None,
                    }
                } else if b.is_ascii_digit() {
                    Some((b - b'0') as u32)
                } else {
                    None
                };
                let Some(d) = digit else {
                    break;
                };
                let radix = if is_hex { 16 } else { 10 };
                code = code.saturating_mul(radix).saturating_add(d).min(0x11_0000);
                idx += 1;
            }
            if idx > digit_start {
                out.push(map_numeric_entity(code, in_attribute));
                pos = if idx < len && bytes[idx] == b';' {
                    idx + 1
                } else {
                    idx
                };
                continue;
            }
        } else if amp + 1 < len && bytes[amp + 1].is_ascii_alphabetic() {
            // 2. Named character reference: try full ';'-terminated match first, then legacy prefix
            let max_end = (amp + 1 + 32).min(len);
            let mut name_end = amp + 1;
            while name_end < max_end && bytes[name_end].is_ascii_alphanumeric() {
                name_end += 1;
            }
            let name = &input[amp + 1..name_end];
            if name_end < len && bytes[name_end] == b';' {
                if let Some(decoded) = lookup_named_entity(name, in_attribute) {
                    out.push_str(decoded);
                    pos = name_end + 1;
                    continue;
                }
            }
            let max_legacy = name.len().min(6);
            let mut matched = None;
            for plen in (2..=max_legacy).rev() {
                let prefix = &name[..plen];
                if crate::entities::is_legacy_html5_entity(prefix) {
                    let next_byte = bytes.get(amp + 1 + plen).copied();
                    let blocked_in_attr = in_attribute
                        && next_byte.is_some_and(|b| b == b'=' || b.is_ascii_alphanumeric());
                    if !blocked_in_attr {
                        if let Some(decoded) = lookup_named_entity(prefix, in_attribute) {
                            matched = Some((plen, decoded));
                        }
                    }
                    break;
                }
            }
            if let Some((plen, decoded)) = matched {
                out.push_str(decoded);
                pos = amp + 1 + plen;
                continue;
            }
        }

        out.push('&');
        pos = amp + 1;
    }

    out
}

fn lookup_named_entity(entity: &str, in_attribute: bool) -> Option<&'static str> {
    if !in_attribute {
        match entity {
            "nbsp" | "ensp" | "emsp" | "thinsp" => return Some(" "),
            "shy" => return Some(""),
            _ => {}
        }
    }
    crate::entities::lookup_html5_entity(entity)
}

fn map_numeric_entity(code: u32, in_attribute: bool) -> char {
    match code {
        0x00 => '\u{FFFD}',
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
        0x00A0 if !in_attribute => ' ',
        other => char::from_u32(other).unwrap_or('\u{FFFD}'),
    }
}

// ---------------------------------------------------------------------------
// Title & Declared Web Links (parity with declared-web-links.ts)
// ---------------------------------------------------------------------------

fn find_base_href(dom: &Dom) -> Option<&str> {
    for id in 1..dom.nodes.len() {
        if dom.tag(id) == Some("base") {
            if let Some(href) = dom.attr(id, "href") {
                if !href.is_empty() {
                    return Some(href);
                }
            }
        }
    }
    None
}

fn extract_document_title(dom: &Dom) -> String {
    for id in 1..dom.nodes.len() {
        if dom.tag(id) == Some("title") {
            let text = collapse_ws(&collect_raw_text(dom, id));
            if !text.is_empty() {
                return text;
            }
        }
    }
    for id in 1..dom.nodes.len() {
        if dom.tag(id) == Some("meta") {
            let prop = dom.attr(id, "property").or_else(|| dom.attr(id, "name"));
            if matches!(prop, Some("og:title") | Some("twitter:title")) {
                if let Some(content) = dom.attr(id, "content") {
                    let text = collapse_ws(content);
                    if !text.is_empty() {
                        return text;
                    }
                }
            }
        }
    }
    String::new()
}

fn extract_first_heading(dom: &Dom, root: usize) -> Option<String> {
    let mut stack = vec![root];
    let mut visited = 0usize;
    while let Some(id) = stack.pop() {
        visited += 1;
        if visited > MAX_NODES {
            break;
        }
        if is_explicitly_hidden(dom, id) {
            continue;
        }
        if dom.tag(id) == Some("h1") {
            let text = collapse_ws(&collect_visible_text(dom, id));
            if !text.is_empty() {
                return Some(text);
            }
        }
        for &child in dom.nodes[id].children.iter().rev() {
            stack.push(child);
        }
    }
    None
}

fn extract_heading_from_markdown(md: &str) -> Option<String> {
    for line in md.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("# ") {
            let t = rest.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

fn is_declaration_relation(rel: &str) -> bool {
    matches!(
        rel,
        "api-catalog" | "describedby" | "service-desc" | "service-doc" | "service-meta"
    )
}

fn declared_relations(raw: Option<&str>) -> Vec<String> {
    let Some(value) = raw else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for token in value.split_whitespace() {
        let lower = token.to_ascii_lowercase();
        if is_declaration_relation(&lower) && seen.insert(lower.clone()) {
            out.push(lower);
        }
    }
    out
}

fn resolve_http_url(value: &str, base_url: &str) -> Option<String> {
    if value.is_empty() || value.len() > MAX_DECLARED_URL_LENGTH {
        return None;
    }
    let resolved = match Url::parse(base_url) {
        Ok(base) => base.join(value).ok()?,
        Err(_) => Url::parse(value).ok()?,
    };
    let href = resolved.as_str();
    if href.len() > MAX_DECLARED_URL_LENGTH {
        return None;
    }
    if resolved.scheme() == "http" || resolved.scheme() == "https" {
        Some(href.to_string())
    } else {
        None
    }
}

fn normalize_link_type(value: Option<&str>) -> Option<String> {
    let raw = value?;
    let collapsed = collapse_ws(raw);
    if collapsed.is_empty() {
        return None;
    }
    let truncated: String = collapsed.chars().take(160).collect();
    if truncated.is_empty() {
        None
    } else {
        Some(truncated)
    }
}

fn add_declared_link(
    links: &mut Vec<DeclaredWebLink>,
    index_by_url: &mut HashMap<String, usize>,
    url: Option<String>,
    relations: Vec<String>,
    media_type: Option<&str>,
) {
    let Some(url) = url else {
        return;
    };
    if relations.is_empty() {
        return;
    }
    if let Some(&idx) = index_by_url.get(&url) {
        let existing = &mut links[idx];
        for rel in relations {
            if !existing.relations.contains(&rel) {
                existing.relations.push(rel);
            }
        }
        if existing.r#type.is_none() {
            existing.r#type = normalize_link_type(media_type);
        }
        return;
    }
    if links.len() >= MAX_DECLARED_LINKS {
        return;
    }
    let idx = links.len();
    index_by_url.insert(url.clone(), idx);
    links.push(DeclaredWebLink {
        url,
        relations,
        r#type: normalize_link_type(media_type),
    });
}

fn discover_declared_links(
    dom: &Dom,
    link_header: Option<&str>,
    response_url: &str,
    document_base: &str,
) -> Vec<DeclaredWebLink> {
    let mut links = Vec::new();
    let mut index_by_url = HashMap::new();

    if let Some(header) = link_header {
        if let Some(parts) = split_outside_syntax(header, ',', true) {
            for raw_entry in parts {
                let value = raw_entry.trim();
                if value.is_empty() {
                    continue;
                }
                let Some(rest) = value.strip_prefix('<') else {
                    continue;
                };
                let Some(gt) = rest.find('>') else {
                    continue;
                };
                let target = &rest[..gt];
                let param_str = &rest[gt + 1..];
                let Some(params) = parse_link_parameters(param_str) else {
                    continue;
                };
                if params.contains_key("anchor") {
                    continue;
                }
                let rels = declared_relations(params.get("rel").map(String::as_str));
                let resolved = resolve_http_url(target, response_url);
                add_declared_link(
                    &mut links,
                    &mut index_by_url,
                    resolved,
                    rels,
                    params.get("type").map(String::as_str),
                );
                if links.len() >= MAX_DECLARED_LINKS {
                    break;
                }
            }
        }
    }

    if links.len() < MAX_DECLARED_LINKS {
        for id in 1..dom.nodes.len() {
            let Some(tag) = dom.tag(id) else {
                continue;
            };
            if tag != "link" && tag != "a" {
                continue;
            }
            let (Some(rel), Some(href)) = (dom.attr(id, "rel"), dom.attr(id, "href")) else {
                continue;
            };
            let rels = declared_relations(Some(rel));
            if rels.is_empty() {
                continue;
            }
            let resolved = resolve_http_url(href, document_base);
            add_declared_link(
                &mut links,
                &mut index_by_url,
                resolved,
                rels,
                dom.attr(id, "type"),
            );
            if links.len() >= MAX_DECLARED_LINKS {
                break;
            }
        }
    }

    links
}

fn split_outside_syntax(input: &str, separator: char, protect_targets: bool) -> Option<Vec<&str>> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_target = false;
    let mut in_quotes = false;
    let mut escaped = false;

    for (idx, ch) in input.char_indices() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
            continue;
        }
        if ch == '"' && !in_target {
            in_quotes = true;
        } else if protect_targets && ch == '<' {
            in_target = true;
        } else if protect_targets && ch == '>' {
            in_target = false;
        } else if ch == separator && !in_target {
            parts.push(&input[start..idx]);
            start = idx + ch.len_utf8();
        }
    }
    if in_quotes || in_target {
        return None;
    }
    parts.push(&input[start..]);
    Some(parts)
}

fn is_http_token_char(b: u8) -> bool {
    matches!(
        b,
        b'!' | b'#'
            | b'$'
            | b'%'
            | b'&'
            | b'\''
            | b'*'
            | b'+'
            | b'-'
            | b'.'
            | b'^'
            | b'_'
            | b'`'
            | b'|'
            | b'~'
            | b'0'..=b'9'
            | b'A'..=b'Z'
            | b'a'..=b'z'
    )
}

fn parse_link_parameters(input: &str) -> Option<HashMap<String, String>> {
    let parts = split_outside_syntax(input, ';', false)?;
    let first = parts.first()?;
    if !first.trim().is_empty() {
        return None;
    }
    let mut params = HashMap::new();
    for part in &parts[1..] {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            return None;
        }
        let (name_raw, val_raw) = match trimmed.find('=') {
            Some(eq) => (trimmed[..eq].trim_end(), Some(trimmed[eq + 1..].trim_start())),
            None => (trimmed, None),
        };
        if name_raw.is_empty() || !name_raw.bytes().all(is_http_token_char) {
            return None;
        }
        let name = name_raw.to_ascii_lowercase();
        let value = match val_raw {
            None => String::new(),
            Some(v) if v.starts_with('"') => {
                if !v.ends_with('"') || v.len() < 2 {
                    return None;
                }
                let inner = &v[1..v.len() - 1];
                let mut unescaped = String::with_capacity(inner.len());
                let mut chars = inner.chars();
                while let Some(c) = chars.next() {
                    if c == '\\' {
                        let next = chars.next()?;
                        unescaped.push(next);
                    } else if c == '"' {
                        return None;
                    } else {
                        unescaped.push(c);
                    }
                }
                unescaped
            }
            Some(v) => {
                if v.is_empty() || v.chars().any(char::is_whitespace) {
                    return None;
                }
                v.to_string()
            }
        };
        params.entry(name).or_insert(value);
    }
    Some(params)
}

// ---------------------------------------------------------------------------
// Boilerplate Filtering & Main Content Readability Selection
// ---------------------------------------------------------------------------

fn is_explicitly_hidden(dom: &Dom, id: usize) -> bool {
    let Some(tag) = dom.tag(id) else {
        return false;
    };
    if matches!(
        tag,
        "head"
            | "meta"
            | "link"
            | "title"
            | "base"
            | "script"
            | "style"
            | "noscript"
            | "template"
            | "svg"
            | "canvas"
            | "iframe"
            | "object"
            | "embed"
            | "applet"
            | "audio"
            | "video"
            | "source"
            | "track"
            | "map"
            | "area"
            | "dialog"
            | "input"
            | "select"
            | "option"
            | "optgroup"
            | "datalist"
            | "textarea"
            | "button"
            | "meter"
            | "progress"
    ) {
        return true;
    }
    if dom.has_attr(id, "hidden") {
        return true;
    }
    if dom
        .attr(id, "aria-hidden")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("true"))
    {
        return true;
    }
    if let Some(style) = dom.attr(id, "style") {
        if has_hidden_inline_style(style) {
            return true;
        }
    }
    false
}

fn has_hidden_inline_style(style: &str) -> bool {
    for decl in style.split(';') {
        let Some((prop, val)) = decl.split_once(':') else {
            continue;
        };
        let prop = prop.trim();
        let val = val.trim().trim_end_matches("!important").trim();
        if (prop.eq_ignore_ascii_case("display") && val.eq_ignore_ascii_case("none"))
            || (prop.eq_ignore_ascii_case("visibility") && val.eq_ignore_ascii_case("hidden"))
        {
            return true;
        }
    }
    false
}

fn is_non_header_boilerplate(dom: &Dom, id: usize, selected_root: usize) -> bool {
    if id == selected_root {
        return false;
    }
    let Some(tag) = dom.tag(id) else {
        return false;
    };
    if matches!(tag, "nav" | "footer" | "aside") {
        return true;
    }
    if let Some(role) = dom.attr(id, "role") {
        let r = role.trim().to_ascii_lowercase();
        if matches!(
            r.as_str(),
            "navigation"
                | "banner"
                | "contentinfo"
                | "complementary"
                | "search"
                | "menubar"
                | "menu"
                | "toolbar"
                | "dialog"
                | "alertdialog"
        ) {
            return true;
        }
    }
    if matches!(tag, "html" | "body" | "main" | "article") {
        return false;
    }

    let class_id = combined_class_id(dom, id);
    !class_id.is_empty() && looks_like_boilerplate(&class_id) && !looks_like_content(&class_id)
}

fn is_boilerplate_element(dom: &Dom, id: usize, selected_root: usize) -> bool {
    if is_non_header_boilerplate(dom, id, selected_root) {
        return true;
    }
    if id == selected_root || dom.tag(id) != Some("header") {
        return false;
    }
    // Preserve headers carrying a visible article heading or substantive non-nav prose;
    // nested <nav> chrome inside a kept header is still filtered separately during traversal.
    if has_visible_heading(dom, id, selected_root, 0) {
        return false;
    }
    let (text_len, link_len) = measure_text_and_links(dom, id, id, false, 0);
    text_len == 0 || (text_len < 300 && (link_len as f64 / text_len as f64) > 0.45)
}

fn has_visible_heading(dom: &Dom, id: usize, selected_root: usize, depth: usize) -> bool {
    if depth >= MAX_DEPTH || is_explicitly_hidden(dom, id) {
        return false;
    }
    for &child in &dom.nodes[id].children {
        if is_explicitly_hidden(dom, child) || is_non_header_boilerplate(dom, child, selected_root)
        {
            continue;
        }
        if let Some(tag) = dom.tag(child) {
            if matches!(tag, "h1" | "h2" | "h3" | "h4" | "h5" | "h6")
                && !collect_visible_text(dom, child).trim().is_empty()
            {
                return true;
            }
        }
        if has_visible_heading(dom, child, selected_root, depth + 1) {
            return true;
        }
    }
    false
}

fn combined_class_id(dom: &Dom, id: usize) -> String {
    let class = dom.attr(id, "class").unwrap_or("");
    let elem_id = dom.attr(id, "id").unwrap_or("");
    if class.is_empty() && elem_id.is_empty() {
        return String::new();
    }
    format!("{} {}", class, elem_id).to_ascii_lowercase()
}

fn looks_like_boilerplate(haystack: &str) -> bool {
    const NEGATIVES: &[&str] = &[
        "sidebar",
        "side-bar",
        "sidenav",
        "navbar",
        "nav-bar",
        "navigation",
        "breadcrumb",
        "footer",
        "cookie",
        "consent",
        "advert",
        "ad-slot",
        "ad-banner",
        "sponsored",
        "newsletter",
        "subscribe",
        "social-share",
        "share-buttons",
        "related-posts",
        "related-articles",
        "comments",
        "comment-list",
        "disqus",
        "table-of-contents",
        "pagination",
        "pager",
        "popup",
        "modal",
        "overlay",
        "skip-link",
        "sr-only",
        "visually-hidden",
        "screen-reader",
        "masthead",
        "menu-bar",
        "topbar",
        "top-bar",
        "bottom-bar",
    ];
    NEGATIVES.iter().any(|p| haystack.contains(p))
}

fn looks_like_content(haystack: &str) -> bool {
    const POSITIVES: &[&str] = &[
        "article",
        "content",
        "main",
        "prose",
        "markdown",
        "post-body",
        "entry-body",
        "story",
        "documentation",
        "doc-body",
    ];
    POSITIVES.iter().any(|p| haystack.contains(p))
}

fn has_hidden_ancestor(dom: &Dom, mut id: usize) -> bool {
    let mut hops = 0;
    while let Some(parent) = dom.nodes[id].parent {
        hops += 1;
        if hops > MAX_DEPTH {
            return true;
        }
        if is_explicitly_hidden(dom, parent) {
            return true;
        }
        id = parent;
    }
    false
}

fn find_body(dom: &Dom) -> usize {
    for id in 1..dom.nodes.len() {
        if dom.tag(id) == Some("body") && !is_explicitly_hidden(dom, id) {
            return id;
        }
    }
    0
}

fn select_main_root(dom: &Dom) -> usize {
    // Pass 1: Explicit semantic landmarks (<main>, [role="main"], <article>)
    // Even if wrapped inside an <aside>, explicit <main>/<article> beats boilerplate wrappers.
    let mut best_landmark: Option<(usize, f64, usize)> = None;
    for id in 1..dom.nodes.len() {
        if is_explicitly_hidden(dom, id) || has_hidden_ancestor(dom, id) {
            continue;
        }
        let is_main = dom.tag(id) == Some("main")
            || dom
                .attr(id, "role")
                .is_some_and(|r| r.trim().eq_ignore_ascii_case("main"));
        let is_article = dom.tag(id) == Some("article");
        if !is_main && !is_article {
            continue;
        }
        let (text_len, link_len) = text_and_link_lengths(dom, id, id, 0);
        if text_len == 0 {
            continue;
        }
        let link_density = link_len as f64 / text_len as f64;
        let density_factor = (1.0 - link_density * 0.7).max(0.15);
        let landmark_bonus = if is_main { 1.15 } else { 1.0 };
        let score = (text_len as f64) * density_factor * landmark_bonus;
        let replace = match best_landmark {
            None => true,
            Some((_, best_score, _)) => score > best_score,
        };
        if replace {
            best_landmark = Some((id, score, text_len));
        }
    }

    if let Some((landmark_id, _, text_len)) = best_landmark {
        if text_len >= 150 {
            return landmark_id;
        }
    }

    // Pass 2: Readability-style container scoring inside <body>
    let body = find_body(dom);
    let mut scores: HashMap<usize, f64> = HashMap::new();
    score_subtree(dom, body, body, &mut scores, 0);

    let mut best_container: Option<(usize, f64)> = None;
    for (cand_id, raw_score) in scores {
        if raw_score <= 0.0 || cand_id == 0 {
            continue;
        }
        let (text_len, link_len) = text_and_link_lengths(dom, cand_id, cand_id, 0);
        if text_len < 100 {
            continue;
        }
        let link_density = link_len as f64 / text_len as f64;
        let class_id = combined_class_id(dom, cand_id);
        let class_weight = if looks_like_content(&class_id) {
            1.35
        } else if looks_like_boilerplate(&class_id) {
            0.35
        } else {
            1.0
        };
        let final_score = raw_score * class_weight * (1.0 - link_density * 0.85).max(0.1);
        let replace = match best_container {
            None => true,
            Some((_, best_score)) => final_score > best_score,
        };
        if replace {
            best_container = Some((cand_id, final_score));
        }
    }

    if let Some((cand_id, _)) = best_container {
        return cand_id;
    }

    if let Some((landmark_id, _, _)) = best_landmark {
        return landmark_id;
    }

    body
}

fn score_subtree(
    dom: &Dom,
    id: usize,
    root: usize,
    scores: &mut HashMap<usize, f64>,
    depth: usize,
) {
    if depth >= MAX_DEPTH || is_explicitly_hidden(dom, id) || is_boilerplate_element(dom, id, root)
    {
        return;
    }

    if let Some(tag) = dom.tag(id) {
        if matches!(tag, "p" | "pre" | "blockquote" | "li" | "td" | "dd") {
            let text = collect_visible_text(dom, id);
            let trimmed = text.trim();
            let char_len = trimmed.chars().count();
            if char_len >= 25 {
                let commas = trimmed.matches([',', '，', ';', '。']).count() as f64;
                let pts = 1.0 + commas + ((char_len as f64) / 100.0).min(4.0);
                if let Some(parent) = dom.nodes[id].parent {
                    *scores.entry(parent).or_insert(0.0) += pts;
                    if let Some(grand) = dom.nodes[parent].parent {
                        *scores.entry(grand).or_insert(0.0) += pts * 0.5;
                    }
                }
            }
        } else if matches!(tag, "div" | "section") {
            // Direct text inside div/section without <p> wrappers
            let direct_len: usize = dom.nodes[id]
                .children
                .iter()
                .filter_map(|&c| match &dom.nodes[c].kind {
                    NodeKind::Text(t) => Some(t.trim().chars().count()),
                    _ => None,
                })
                .sum();
            if direct_len >= 40 {
                let pts = 1.0 + ((direct_len as f64) / 100.0).min(4.0);
                *scores.entry(id).or_insert(0.0) += pts;
                if let Some(parent) = dom.nodes[id].parent {
                    *scores.entry(parent).or_insert(0.0) += pts * 0.5;
                }
            }
        }
    }

    for &child in &dom.nodes[id].children {
        score_subtree(dom, child, root, scores, depth + 1);
    }
}

fn measure_text_and_links(
    dom: &Dom,
    id: usize,
    selected_root: usize,
    check_boilerplate: bool,
    depth: usize,
) -> (usize, usize) {
    let skip_boilerplate = if check_boilerplate {
        is_boilerplate_element(dom, id, selected_root)
    } else {
        is_non_header_boilerplate(dom, id, selected_root)
    };
    if depth >= MAX_DEPTH || is_explicitly_hidden(dom, id) || skip_boilerplate {
        return (0, 0);
    }
    match &dom.nodes[id].kind {
        NodeKind::Text(t) => {
            let n = t.split_whitespace().map(|w| w.chars().count() + 1).sum();
            (n, 0)
        }
        NodeKind::Element { tag, .. } => {
            let mut total = 0usize;
            let mut link = 0usize;
            for &child in &dom.nodes[id].children {
                let (ct, cl) =
                    measure_text_and_links(dom, child, selected_root, check_boilerplate, depth + 1);
                total += ct;
                link += cl;
            }
            if tag == "a" {
                link = total;
            }
            (total, link)
        }
        NodeKind::Document => {
            let mut total = 0usize;
            let mut link = 0usize;
            for &child in &dom.nodes[id].children {
                let (ct, cl) =
                    measure_text_and_links(dom, child, selected_root, check_boilerplate, depth + 1);
                total += ct;
                link += cl;
            }
            (total, link)
        }
    }
}

fn text_and_link_lengths(
    dom: &Dom,
    id: usize,
    selected_root: usize,
    depth: usize,
) -> (usize, usize) {
    measure_text_and_links(dom, id, selected_root, true, depth)
}

fn collect_raw_text(dom: &Dom, id: usize) -> String {
    let mut out = String::new();
    let mut stack = vec![id];
    while let Some(cur) = stack.pop() {
        match &dom.nodes[cur].kind {
            NodeKind::Text(t) => out.push_str(t),
            _ => {
                for &child in dom.nodes[cur].children.iter().rev() {
                    stack.push(child);
                }
            }
        }
    }
    out
}

fn collect_visible_text(dom: &Dom, id: usize) -> String {
    let mut out = String::new();
    let mut stack = vec![id];
    while let Some(cur) = stack.pop() {
        if cur != id && is_explicitly_hidden(dom, cur) {
            continue;
        }
        match &dom.nodes[cur].kind {
            NodeKind::Text(t) => out.push_str(t),
            _ => {
                for &child in dom.nodes[cur].children.iter().rev() {
                    stack.push(child);
                }
            }
        }
    }
    out
}

fn collapse_ws(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_ws = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !in_ws && !out.is_empty() {
                out.push(' ');
                in_ws = true;
            }
        } else {
            out.push(ch);
            in_ws = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

// ---------------------------------------------------------------------------
// HTML -> Markdown Renderer
// ---------------------------------------------------------------------------

struct RenderCtx<'a> {
    dom: &'a Dom,
    base_url: Option<&'a Url>,
    selected_root: usize,
    depth_exceeded: bool,
    table_overflow: bool,
}

impl<'a> RenderCtx<'a> {
    fn resolve_url(&self, raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("javascript:")
            || lower.starts_with("vbscript:")
            || lower.starts_with("data:")
            || trimmed.starts_with('#')
        {
            return None;
        }
        if let Some(base) = self.base_url {
            if let Ok(joined) = base.join(trimmed) {
                if matches!(joined.scheme(), "http" | "https" | "mailto") {
                    return Some(joined.to_string());
                }
                return None;
            }
        }
        if let Ok(parsed) = Url::parse(trimmed) {
            if matches!(parsed.scheme(), "http" | "https" | "mailto") {
                return Some(parsed.to_string());
            }
        }
        None
    }

    fn render_block_children(
        &mut self,
        id: usize,
        out: &mut String,
        list_depth: usize,
        depth: usize,
    ) {
        if depth >= MAX_DEPTH {
            if !self.dom.nodes[id].children.is_empty() {
                self.depth_exceeded = true;
            }
            return;
        }
        for &child in &self.dom.nodes[id].children {
            self.render_node(child, out, list_depth, depth + 1, false);
        }
    }

    fn render_node(
        &mut self,
        id: usize,
        out: &mut String,
        list_depth: usize,
        depth: usize,
        in_inline: bool,
    ) {
        if is_explicitly_hidden(self.dom, id)
            || is_boilerplate_element(self.dom, id, self.selected_root)
        {
            return;
        }
        if depth >= MAX_DEPTH {
            self.depth_exceeded = true;
            return;
        }

        match &self.dom.nodes[id].kind {
            NodeKind::Document => {
                self.render_block_children(id, out, list_depth, depth);
            }
            NodeKind::Text(text) => {
                push_collapsed_inline_text(out, text, in_inline);
            }
            NodeKind::Element { tag, .. } => match tag.as_str() {
                "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                    let level = (tag.as_bytes()[1] - b'0') as usize;
                    let mut inner = String::new();
                    self.render_inline_children(id, &mut inner, depth + 1);
                    let heading = collapse_ws(&inner);
                    if !heading.is_empty() {
                        ensure_blank_line(out);
                        for _ in 0..level {
                            out.push('#');
                        }
                        out.push(' ');
                        out.push_str(&heading);
                        out.push_str("\n\n");
                    }
                }
                "p" | "address" | "figcaption" | "summary" => {
                    let mut inner = String::new();
                    self.render_inline_children(id, &mut inner, depth + 1);
                    let trimmed = trim_inline_block(&inner);
                    if !trimmed.is_empty() {
                        ensure_blank_line(out);
                        out.push_str(&trimmed);
                        out.push_str("\n\n");
                    }
                }
                "br" => {
                    out.push('\n');
                }
                "hr" => {
                    ensure_blank_line(out);
                    out.push_str("---\n\n");
                }
                "pre" => {
                    self.render_pre(id, out);
                }
                "blockquote" => {
                    let mut inner = String::new();
                    self.render_block_children(id, &mut inner, 0, depth + 1);
                    let normalized = normalize_markdown(&inner);
                    if !normalized.is_empty() {
                        ensure_blank_line(out);
                        for line in normalized.lines() {
                            if line.is_empty() {
                                out.push_str(">\n");
                            } else {
                                out.push_str("> ");
                                out.push_str(line);
                                out.push('\n');
                            }
                        }
                        out.push('\n');
                    }
                }
                "ul" | "ol" => {
                    self.render_list(id, tag == "ol", out, list_depth, depth + 1);
                }
                "dl" => {
                    self.render_dl(id, out, depth + 1);
                }
                "table" => {
                    self.render_table(id, out, list_depth, depth + 1);
                }
                "strong" | "b" => {
                    self.render_emphasis(id, "**", out, depth + 1, in_inline);
                }
                "em" | "i" => {
                    self.render_emphasis(id, "*", out, depth + 1, in_inline);
                }
                "del" | "s" | "strike" => {
                    self.render_emphasis(id, "~~", out, depth + 1, in_inline);
                }
                "code" | "kbd" | "samp" | "tt" => {
                    let raw = collect_visible_text(self.dom, id);
                    let leading_space = raw.chars().next().is_some_and(char::is_whitespace);
                    let trailing_space = raw.chars().next_back().is_some_and(char::is_whitespace);
                    let text = collapse_ws(&raw);
                    if text.is_empty() {
                        if leading_space || trailing_space {
                            push_inline_space(out, in_inline);
                        }
                    } else {
                        if leading_space {
                            push_inline_space(out, in_inline);
                        }
                        push_inline_code(out, &text);
                        if trailing_space {
                            out.push(' ');
                        }
                    }
                }
                "a" => {
                    self.render_link(id, out, depth + 1, in_inline);
                }
                "img" => {
                    self.render_image(id, out);
                }
                "div" | "section" | "article" | "main" | "header" | "figure" | "details"
                | "body" | "html" | "form" | "fieldset" => {
                    if in_inline {
                        self.render_inline_children(id, out, depth + 1);
                    } else {
                        let start_len = out.len();
                        ensure_block_break(out);
                        let before_children = out.len();
                        self.render_block_children(id, out, list_depth, depth + 1);
                        if out.len() == before_children {
                            out.truncate(start_len);
                        } else {
                            ensure_block_break(out);
                        }
                    }
                }
                _ => {
                    for &child in &self.dom.nodes[id].children {
                        self.render_node(child, out, list_depth, depth + 1, in_inline);
                    }
                }
            },
        }
    }

    fn render_inline_children(&mut self, id: usize, out: &mut String, depth: usize) {
        if depth >= MAX_DEPTH {
            if !self.dom.nodes[id].children.is_empty() {
                self.depth_exceeded = true;
            }
            return;
        }
        for &child in &self.dom.nodes[id].children {
            self.render_node(child, out, 0, depth + 1, true);
        }
    }

    fn render_emphasis(
        &mut self,
        id: usize,
        marker: &str,
        out: &mut String,
        depth: usize,
        in_inline: bool,
    ) {
        let mut inner = String::new();
        self.render_inline_children(id, &mut inner, depth);
        let leading_space = inner.starts_with(char::is_whitespace);
        let trailing_space = inner.ends_with(char::is_whitespace);
        let core = inner.trim();
        if core.is_empty() {
            if leading_space || trailing_space {
                push_inline_space(out, in_inline);
            }
            return;
        }
        if leading_space {
            push_inline_space(out, in_inline);
        }
        out.push_str(marker);
        out.push_str(core);
        out.push_str(marker);
        if trailing_space {
            out.push(' ');
        }
    }

    fn render_link(&mut self, id: usize, out: &mut String, depth: usize, in_inline: bool) {
        let mut inner = String::new();
        self.render_inline_children(id, &mut inner, depth);
        let leading_space = inner.starts_with(char::is_whitespace);
        let trailing_space = inner.ends_with(char::is_whitespace);
        let label = collapse_ws(&inner);
        let href = self.dom.attr(id, "href").and_then(|h| self.resolve_url(h));

        if label.is_empty() {
            if leading_space || trailing_space {
                push_inline_space(out, in_inline);
            }
            return;
        }
        if leading_space {
            push_inline_space(out, in_inline);
        }
        match href {
            Some(url) => {
                let escaped_label = label.replace('[', "\\[").replace(']', "\\]");
                let escaped_url = url.replace(')', "%29").replace(' ', "%20");
                out.push('[');
                out.push_str(&escaped_label);
                out.push_str("](");
                out.push_str(&escaped_url);
                out.push(')');
            }
            None => {
                out.push_str(&label);
            }
        }
        if trailing_space {
            out.push(' ');
        }
    }

    fn render_image(&mut self, id: usize, out: &mut String) {
        // Skip 1x1 tracking pixels
        if self.dom.attr(id, "width") == Some("1") && self.dom.attr(id, "height") == Some("1") {
            return;
        }
        let alt = self
            .dom
            .attr(id, "alt")
            .map(collapse_ws)
            .unwrap_or_default();
        let src = self
            .dom
            .attr(id, "src")
            .or_else(|| self.dom.attr(id, "data-src"))
            .and_then(|s| self.resolve_url(s));

        if let Some(url) = src {
            if alt.is_empty() && url.is_empty() {
                return;
            }
            let escaped_alt = alt.replace('[', "\\[").replace(']', "\\]");
            let escaped_url = url.replace(')', "%29").replace(' ', "%20");
            out.push_str("![");
            out.push_str(&escaped_alt);
            out.push_str("](");
            out.push_str(&escaped_url);
            out.push(')');
        }
    }

    fn render_pre(&mut self, id: usize, out: &mut String) {
        let mut lang = extract_code_lang(self.dom, id);
        if lang.is_none() {
            for &child in &self.dom.nodes[id].children {
                if self.dom.tag(child) == Some("code") {
                    lang = extract_code_lang(self.dom, child);
                    if lang.is_some() {
                        break;
                    }
                }
            }
        }
        let raw = collect_pre_text(self.dom, id);
        let code = raw.trim_matches(|c| c == '\n' || c == '\r');
        if code.trim().is_empty() {
            return;
        }
        let fence = choose_fence(code);
        ensure_blank_line(out);
        out.push_str(&fence);
        if let Some(l) = lang {
            out.push_str(&l);
        }
        out.push('\n');
        out.push_str(code);
        out.push('\n');
        out.push_str(&fence);
        out.push_str("\n\n");
    }

    fn render_list(
        &mut self,
        id: usize,
        ordered: bool,
        out: &mut String,
        list_depth: usize,
        depth: usize,
    ) {
        if depth >= MAX_DEPTH {
            if !self.dom.nodes[id].children.is_empty() {
                self.depth_exceeded = true;
            }
            return;
        }
        let mut num: i64 = if ordered {
            self.dom
                .attr(id, "start")
                .and_then(|s| s.trim().parse::<i64>().ok())
                .unwrap_or(1)
        } else {
            1
        };

        if list_depth == 0 {
            ensure_blank_line(out);
        } else if !out.ends_with('\n') {
            out.push('\n');
        }

        let indent = "  ".repeat(list_depth);
        let mut emitted = false;

        for &child in &self.dom.nodes[id].children {
            if is_explicitly_hidden(self.dom, child) {
                continue;
            }
            if self.dom.tag(child) == Some("li") {
                let mut item_buf = String::new();
                self.render_block_children(child, &mut item_buf, list_depth + 1, depth + 1);
                let item_clean = normalize_markdown(&item_buf);
                if item_clean.is_empty() {
                    continue;
                }
                emitted = true;
                let prefix = if ordered {
                    let p = format!("{indent}{num}. ");
                    num += 1;
                    p
                } else {
                    format!("{indent}- ")
                };
                let cont_indent = " ".repeat(prefix.len());
                for (idx, line) in item_clean.lines().enumerate() {
                    if idx == 0 {
                        out.push_str(&prefix);
                        out.push_str(line);
                    } else if line.is_empty() {
                        // skip excessive blank lines inside list items
                    } else if line.starts_with(&format!("{indent}  ")) {
                        out.push_str(line);
                    } else {
                        out.push_str(&cont_indent);
                        out.push_str(line);
                    }
                    out.push('\n');
                }
            }
        }

        if emitted && list_depth == 0 {
            out.push('\n');
        }
    }

    fn render_dl(&mut self, id: usize, out: &mut String, depth: usize) {
        ensure_blank_line(out);
        for &child in &self.dom.nodes[id].children {
            if is_explicitly_hidden(self.dom, child) {
                continue;
            }
            match self.dom.tag(child) {
                Some("dt") => {
                    let mut buf = String::new();
                    self.render_inline_children(child, &mut buf, depth + 1);
                    let t = collapse_ws(&buf);
                    if !t.is_empty() {
                        out.push_str("**");
                        out.push_str(&t);
                        out.push_str("**\n");
                    }
                }
                Some("dd") => {
                    let mut buf = String::new();
                    self.render_inline_children(child, &mut buf, depth + 1);
                    let t = collapse_ws(&buf);
                    if !t.is_empty() {
                        out.push_str(": ");
                        out.push_str(&t);
                        out.push_str("\n\n");
                    }
                }
                _ => {}
            }
        }
    }

    fn render_table(
        &mut self,
        id: usize,
        out: &mut String,
        list_depth: usize,
        depth: usize,
    ) {
        let mut rows: Vec<(Vec<String>, bool)> = Vec::new();
        let mut caption: Option<String> = None;
        let mut has_nested_table = false;

        collect_table_rows(
            self,
            id,
            &mut rows,
            &mut caption,
            &mut has_nested_table,
            depth,
        );

        if self.table_overflow {
            return;
        }

        let max_cols = rows.iter().map(|(r, _)| r.len()).max().unwrap_or(0);
        if rows.len().saturating_mul(max_cols) > 262_144 {
            self.table_overflow = true;
            return;
        }
        // Unwrap layout tables (nested tables or single-column wrapper tables with huge text)
        if has_nested_table
            || max_cols == 0
            || (max_cols == 1 && rows.len() <= 2 && rows.iter().any(|(r, _)| r[0].len() > 200))
        {
            self.render_block_children(id, out, list_depth, depth + 1);
            return;
        }

        ensure_blank_line(out);
        if let Some(cap) = caption {
            out.push_str("**");
            out.push_str(&cap);
            out.push_str("**\n\n");
        }

        for (row_idx, (cells, _is_header)) in rows.iter().enumerate() {
            out.push('|');
            for col in 0..max_cols {
                let cell = cells.get(col).map(String::as_str).unwrap_or("");
                out.push(' ');
                out.push_str(cell);
                out.push_str(" |");
            }
            out.push('\n');

            if row_idx == 0 {
                out.push('|');
                for _ in 0..max_cols {
                    out.push_str(" --- |");
                }
                out.push('\n');
            }
        }
        out.push('\n');
    }
}

const MAX_TABLE_SPAN_COL: usize = 128;
const MAX_TABLE_SPAN_ROW: usize = 1024;
const MAX_TABLE_EXPANDED_CELLS: usize = 65_536;

fn parse_table_span(raw: Option<&str>, allow_zero: bool) -> Option<usize> {
    let Some(s) = raw else {
        return Some(1);
    };
    let trimmed = s.trim_start_matches(|c: char| c.is_ascii_whitespace());
    let digits: String = trimmed.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return Some(1);
    }
    let val = digits.parse::<usize>().ok()?;
    if val == 0 {
        return Some(if allow_zero { usize::MAX } else { 1 });
    }
    let cap = if allow_zero {
        MAX_TABLE_SPAN_ROW
    } else {
        MAX_TABLE_SPAN_COL
    };
    (val <= cap).then_some(val)
}

fn dec_rowspan(remaining: &mut usize) {
    if *remaining > 0 && *remaining != usize::MAX {
        *remaining -= 1;
    }
}

fn collect_table_rows(
    ctx: &mut RenderCtx<'_>,
    id: usize,
    rows: &mut Vec<(Vec<String>, bool)>,
    caption: &mut Option<String>,
    has_nested_table: &mut bool,
    depth: usize,
) {
    let mut expanded_cells = 0usize;
    collect_table_rows_inner(
        ctx,
        id,
        rows,
        caption,
        has_nested_table,
        &mut expanded_cells,
        depth,
    );
}

fn collect_table_rows_inner(
    ctx: &mut RenderCtx<'_>,
    id: usize,
    rows: &mut Vec<(Vec<String>, bool)>,
    caption: &mut Option<String>,
    has_nested_table: &mut bool,
    expanded_cells: &mut usize,
    depth: usize,
) {
    if ctx.table_overflow {
        return;
    }
    if depth >= MAX_DEPTH {
        if !ctx.dom.nodes[id].children.is_empty() {
            ctx.depth_exceeded = true;
        }
        return;
    }
    let mut active_rowspans: Vec<usize> = Vec::new();
    for &child in &ctx.dom.nodes[id].children {
        if ctx.table_overflow {
            return;
        }
        if is_explicitly_hidden(ctx.dom, child) {
            continue;
        }
        match ctx.dom.tag(child) {
            Some("caption") => {
                let mut buf = String::new();
                ctx.render_inline_children(child, &mut buf, depth + 1);
                let t = collapse_ws(&buf);
                if !t.is_empty() {
                    *caption = Some(t);
                }
            }
            Some("thead") | Some("tbody") | Some("tfoot") => {
                active_rowspans.clear();
                collect_table_rows_inner(
                    ctx,
                    child,
                    rows,
                    caption,
                    has_nested_table,
                    expanded_cells,
                    depth + 1,
                );
            }
            Some("tr") => {
                let mut cells = Vec::new();
                let mut col = 0usize;
                let mut all_th = true;
                let mut saw_cell = false;
                for &cell_id in &ctx.dom.nodes[child].children {
                    if is_explicitly_hidden(ctx.dom, cell_id) {
                        continue;
                    }
                    let tag = ctx.dom.tag(cell_id);
                    if tag == Some("td") || tag == Some("th") {
                        saw_cell = true;
                        if tag == Some("td") {
                            all_th = false;
                        }
                        if subtree_contains_tag(ctx.dom, cell_id, "table") {
                            *has_nested_table = true;
                        }
                        while col < active_rowspans.len() && active_rowspans[col] > 0 {
                            *expanded_cells += 1;
                            if *expanded_cells > MAX_TABLE_EXPANDED_CELLS {
                                ctx.table_overflow = true;
                                return;
                            }
                            cells.push(String::new());
                            dec_rowspan(&mut active_rowspans[col]);
                            col += 1;
                        }
                        let Some(colspan) =
                            parse_table_span(ctx.dom.attr(cell_id, "colspan"), false)
                        else {
                            ctx.table_overflow = true;
                            return;
                        };
                        let Some(rowspan) =
                            parse_table_span(ctx.dom.attr(cell_id, "rowspan"), true)
                        else {
                            ctx.table_overflow = true;
                            return;
                        };
                        let mut cell_buf = String::new();
                        ctx.render_inline_children(cell_id, &mut cell_buf, depth + 2);
                        let clean = collapse_ws(&cell_buf).replace('|', "\\|");
                        for span_idx in 0..colspan {
                            if span_idx > 0 {
                                *expanded_cells += 1;
                                if *expanded_cells > MAX_TABLE_EXPANDED_CELLS {
                                    ctx.table_overflow = true;
                                    return;
                                }
                            }
                            if col < active_rowspans.len() && active_rowspans[col] > 0 {
                                dec_rowspan(&mut active_rowspans[col]);
                            }
                            cells.push(if span_idx == 0 {
                                clean.clone()
                            } else {
                                String::new()
                            });
                            if rowspan > 1 {
                                if col >= active_rowspans.len() {
                                    active_rowspans.resize(col + 1, 0);
                                }
                                let rem = if rowspan == usize::MAX {
                                    usize::MAX
                                } else {
                                    rowspan - 1
                                };
                                active_rowspans[col] = active_rowspans[col].max(rem);
                            }
                            col += 1;
                        }
                    }
                }
                if saw_cell {
                    while col < active_rowspans.len() {
                        if active_rowspans[col] > 0 {
                            *expanded_cells += 1;
                            if *expanded_cells > MAX_TABLE_EXPANDED_CELLS {
                                ctx.table_overflow = true;
                                return;
                            }
                            cells.push(String::new());
                            dec_rowspan(&mut active_rowspans[col]);
                        } else if active_rowspans[col..].iter().any(|&r| r > 0) {
                            cells.push(String::new());
                        } else {
                            break;
                        }
                        col += 1;
                    }
                } else {
                    for rem in &mut active_rowspans {
                        dec_rowspan(rem);
                    }
                }
                if !cells.is_empty() {
                    rows.push((cells, all_th));
                }
            }
            _ => {}
        }
    }
}

fn subtree_contains_tag(dom: &Dom, root: usize, needle: &str) -> bool {
    let mut stack = dom.nodes[root].children.clone();
    while let Some(id) = stack.pop() {
        if dom.tag(id) == Some(needle) {
            return true;
        }
        stack.extend_from_slice(&dom.nodes[id].children);
    }
    false
}

fn collect_pre_text(dom: &Dom, id: usize) -> String {
    let mut out = String::new();
    collect_pre_text_rec(dom, id, &mut out, 0);
    out
}

fn collect_pre_text_rec(dom: &Dom, id: usize, out: &mut String, depth: usize) {
    if depth >= MAX_DEPTH {
        return;
    }
    match &dom.nodes[id].kind {
        NodeKind::Text(t) => out.push_str(t),
        NodeKind::Element { tag, .. } if tag == "br" => out.push('\n'),
        _ => {
            for &child in &dom.nodes[id].children {
                if !is_explicitly_hidden(dom, child) {
                    collect_pre_text_rec(dom, child, out, depth + 1);
                }
            }
        }
    }
}

fn extract_code_lang(dom: &Dom, id: usize) -> Option<String> {
    let class = dom.attr(id, "class")?;
    for token in class.split_whitespace() {
        let lower = token.to_ascii_lowercase();
        let rest = lower
            .strip_prefix("language-")
            .or_else(|| lower.strip_prefix("lang-"));
        if let Some(lang) = rest {
            let clean: String = lang
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '#' | '_' | '.'))
                .collect();
            if !clean.is_empty() {
                return Some(clean);
            }
        }
    }
    None
}

fn choose_fence(code: &str) -> String {
    let mut max_run = 0usize;
    let mut current = 0usize;
    for b in code.bytes() {
        if b == b'`' {
            current += 1;
            if current > max_run {
                max_run = current;
            }
        } else {
            current = 0;
        }
    }
    "`".repeat(max_run.max(2) + 1)
}

fn push_inline_code(out: &mut String, code: &str) {
    let mut max_run = 0usize;
    let mut current = 0usize;
    for b in code.bytes() {
        if b == b'`' {
            current += 1;
            if current > max_run {
                max_run = current;
            }
        } else {
            current = 0;
        }
    }
    let delim = "`".repeat(max_run + 1);
    let needs_pad = code.starts_with('`') || code.ends_with('`');
    out.push_str(&delim);
    if needs_pad {
        out.push(' ');
    }
    out.push_str(code);
    if needs_pad {
        out.push(' ');
    }
    out.push_str(&delim);
}

fn push_inline_space(out: &mut String, in_inline: bool) {
    if (in_inline || !out.is_empty()) && !out.ends_with(char::is_whitespace) {
        out.push(' ');
    }
}

fn push_collapsed_inline_text(out: &mut String, text: &str, preserve_leading: bool) {
    let mut prev_ws = if preserve_leading {
        out.ends_with(char::is_whitespace)
    } else {
        out.is_empty() || out.ends_with(char::is_whitespace)
    };
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(ch);
            prev_ws = false;
        }
    }
}

fn trim_inline_block(s: &str) -> String {
    let lines: Vec<&str> = s.lines().map(str::trim).collect();
    lines.join("\n").trim().to_string()
}

fn ensure_blank_line(out: &mut String) {
    if out.is_empty() {
        return;
    }
    while out.ends_with(' ') || out.ends_with('\t') {
        out.pop();
    }
    if out.ends_with("\n\n") {
        return;
    }
    if out.ends_with('\n') {
        out.push('\n');
    } else {
        out.push_str("\n\n");
    }
}

fn ensure_block_break(out: &mut String) {
    if out.is_empty() || out.ends_with('\n') {
        return;
    }
    while out.ends_with(' ') || out.ends_with('\t') {
        out.pop();
    }
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

fn normalize_markdown(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_fence = false;
    let mut fence_len = 0usize;
    let mut blank_run = 0usize;

    for line in raw.lines() {
        let trimmed_start = line.trim_start();
        if trimmed_start.starts_with("```") {
            let ticks = trimmed_start.bytes().take_while(|&b| b == b'`').count();
            if !in_fence {
                in_fence = true;
                fence_len = ticks;
                blank_run = 0;
                out.push_str(line.trim_end());
                out.push('\n');
                continue;
            } else if ticks >= fence_len && trimmed_start[ticks..].trim().is_empty() {
                in_fence = false;
                fence_len = 0;
                blank_run = 0;
                out.push_str(line.trim_end());
                out.push('\n');
                continue;
            }
        }

        if in_fence {
            out.push_str(line);
            out.push('\n');
            continue;
        }

        let trimmed_end = line.trim_end();
        if trimmed_end.is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !out.is_empty() {
                out.push('\n');
            }
        } else {
            blank_run = 0;
            out.push_str(trimmed_end);
            out.push('\n');
        }
    }

    out.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_article_strips_boilerplate_and_converts_markdown() {
        let body_para = concat!(
            "Rust readability extraction converts structured HTML articles into clean Markdown ",
            "without loading V8 DOM parsers. "
        )
        .repeat(8);
        let html = format!(
            r#"<!doctype html>
            <html>
            <head>
                <title>Systems Guide &amp; Reference</title>
                <style>body {{ color: red; }}</style>
                <script>const x = "<article>fake</article>";</script>
            </head>
            <body>
                <nav><a href="/">Home</a><a href="/about">About</a></nav>
                <aside class="sidebar"><p>Related spam links</p></aside>
                <main>
                    <article>
                        <h1>Systems Guide &mdash; Overview</h1>
                        <p>Intro with <strong>bold</strong>, <em>italic</em>, and
                            <code>inline_fn()</code> plus <a href="/docs/start">relative link</a>.</p>
                        <p>{body_para}</p>
                        <pre><code class="language-rust">fn main() {{
    println!("hello");
}}</code></pre>
                        <blockquote><p>Quoted wisdom &ldquo;here&rdquo;.</p></blockquote>
                        <ul>
                            <li>First item</li>
                            <li>Second item</li>
                        </ul>
                        <ol start="3">
                            <li>Third ordered</li>
                            <li>Fourth ordered</li>
                        </ol>
                        <table>
                            <thead><tr><th>Name</th><th>Value</th></tr></thead>
                            <tbody><tr><td>Alpha</td><td>1|2</td></tr></tbody>
                        </table>
                        <img src="/img/diagram.png" alt="Architecture">
                    </article>
                </main>
                <footer>Copyright 2026</footer>
            </body>
            </html>"#
        );

        let res = extract_html(&html, "https://example.com/blog/post", None);
        assert!(res.useful, "expected useful extraction, got: {}", res.content);
        assert_eq!(res.title, "Systems Guide & Reference");
        assert!(res.content.contains("# Systems Guide \u{2014} Overview"));
        assert!(res.content.contains("**bold**"));
        assert!(res.content.contains("*italic*"));
        assert!(res.content.contains("`inline_fn()`"));
        assert!(res.content.contains("[relative link](https://example.com/docs/start)"));
        assert!(res.content.contains("```rust\nfn main() {\n    println!(\"hello\");\n}\n```"));
        assert!(res.content.contains("> Quoted wisdom \u{201C}here\u{201D}."));
        assert!(res.content.contains("- First item\n- Second item"));
        assert!(res.content.contains("3. Third ordered\n4. Fourth ordered"));
        assert!(res.content.contains("| Name | Value |\n| --- | --- |\n| Alpha | 1\\|2 |"));
        assert!(res.content.contains("![Architecture](https://example.com/img/diagram.png)"));
        assert!(!res.content.contains("Related spam links"));
        assert!(!res.content.contains("Copyright 2026"));
        assert!(!res.content.contains("fake"));
    }

    #[test]
    fn skips_hidden_elements_and_discovers_declared_links() {
        let html = r#"<!doctype html>
        <html>
        <head>
            <title>API Docs</title>
            <base href="/v2/">
            <link rel="stylesheet service-doc" href="docs" type="text/html">
        </head>
        <body>
            <div hidden id="S:a"><p>Hidden payload that must not be extracted even if very long.</p></div>
            <a rel="describedby" href="/schema">Schema</a>
            <a rel="service-desc" href="javascript:alert(1)">Unsafe</a>
        </body>
        </html>"#;

        let link_header = concat!(
            "</catalog>; title=\"API, <catalog>\"; rel=\"API-CATALOG\"; type=\"application/linkset+json\", ",
            "</schema>; rel=\"service-desc\"; type=\"application/schema+json\", ",
            "</anchored>; rel=\"service-doc\"; anchor=\"/other\""
        );

        let res = extract_html(html, "https://example.com/root/start", Some(link_header));
        assert!(!res.useful);
        assert!(!res.content.contains("Hidden payload"));
        assert_eq!(
            res.declared_links,
            vec![
                DeclaredWebLink {
                    url: "https://example.com/catalog".into(),
                    relations: vec!["api-catalog".into()],
                    r#type: Some("application/linkset+json".into()),
                },
                DeclaredWebLink {
                    url: "https://example.com/schema".into(),
                    relations: vec!["service-desc".into(), "describedby".into()],
                    r#type: Some("application/schema+json".into()),
                },
                DeclaredWebLink {
                    url: "https://example.com/v2/docs".into(),
                    relations: vec!["service-doc".into()],
                    r#type: Some("text/html".into()),
                },
            ]
        );
    }

    #[test]
    fn decodes_numeric_and_named_entities() {
        assert_eq!(
            decode_entities("A &amp; B &lt;3&gt; &#39;hi&#39; &#x1F680; &nbsp;&mdash; &micro;m &equiv; &unknown;"),
            "A & B <3> 'hi' \u{1F680}  \u{2014} \u{00B5}m \u{2261} &unknown;"
        );
        assert_eq!(
            decode_entities("می&zwnj;روم 👩&zwj;💻 soft&shy;hyphen"),
            "می\u{200C}روم 👩\u{200D}💻 softhyphen"
        );
        assert_eq!(
            decode_entities("Brand: AT&ampT. Copyright: &copy 2026. Price: &#36 100. &notin; &notit;"),
            "Brand: AT&T. Copyright: \u{00A9} 2026. Price: $ 100. \u{2209} \u{00AC}it;"
        );
        assert_eq!(
            decode_entities_attr("/search?a=1&copy=2&ampb=3&amp;c=4&reg 5&#36 6"),
            "/search?a=1&copy=2&ampb=3&c=4\u{00AE} 5$ 6"
        );
        let prose = concat!(
            "Measurements of 10 &micro;m with a &equiv; b and joiners می&zwnj;روم 👩&zwj;💻 ",
            "Brand: AT&ampT. Copyright: &copy 2026. Price: &#36 100. "
        )
        .repeat(12);
        let html = format!(
            concat!(
                "<!doctype html><html><head><title>Units</title></head><body><main><article>",
                "<p>{} <a href=\"/search?a=1&copy=2&amp;b=3\">Search</a></p>",
                "</article></main></body></html>"
            ),
            prose
        );
        let res = extract_html(&html, "https://example.com/units", None);
        assert!(res.useful);
        assert!(res.content.contains("10 \u{00B5}m"));
        assert!(res.content.contains("a \u{2261} b"));
        assert!(res.content.contains("می\u{200C}روم 👩\u{200D}💻"));
        assert!(res.content.contains("Brand: AT&T. Copyright: \u{00A9} 2026. Price: $ 100."));
        assert!(res.content.contains("[Search](https://example.com/search?a=1&copy=2&b=3)"));
        assert!(!res.content.contains("&micro;"));
        assert!(!res.content.contains("&equiv;"));
        assert!(!res.content.contains("&zwj;"));
        assert!(!res.content.contains("&zwnj;"));
    }

    #[test]
    fn extracts_main_even_when_nested_in_aside() {
        let article = "Useful nested main content with detailed technical prose. ".repeat(20);
        let html = format!(
            concat!(
                "<!doctype html><html><head><title>Nested</title></head>",
                "<body><article>Loading...</article><aside><main>{}</main></aside></body></html>"
            ),
            article
        );
        let res = extract_html(&html, "https://example.com/nested", None);
        assert!(res.useful);
        assert_eq!(res.title, "Nested");
        assert!(res.content.contains("Useful nested main content"));
    }

    #[test]
    fn marks_html_unsuccessful_when_dom_node_limit_is_reached() {
        let mut html = String::from(
            "<!doctype html><html><head><title>Huge</title></head><body><main><article><p>",
        );
        for _ in 0..130_000 {
            html.push_str("<span>x</span>");
        }
        html.push_str("SENTINEL_TAIL</p></article></main></body></html>");
        let res = extract_html(&html, "https://example.com/huge", None);
        assert!(!res.useful, "truncated DOM must fall back to JS extractor");
    }

    #[test]
    fn handles_deep_nesting_nested_svg_fenced_backticks_and_utf8() {
        let deep_open = "<div>".repeat(400);
        let deep_close = "</div>".repeat(400);
        let cjk = "系统架构文档支持多字节中文内容与安全解析。".repeat(30);
        let html = format!(
            r#"<!doctype html><html><head><title>深度测试 &#147;UTF-8&#148;</title></head><body>
                <svg><svg><text>SVG noise must vanish</text></svg></svg>
                {deep_open}
                <article>
                    <h2>示例</h2>
                    <p>{cjk}</p>
                    <pre><code class="language-md">```
nested fence
```</code></pre>
                    <ul><li>Outer<ul><li>Inner item</li></ul></li></ul>
                </article>
                {deep_close}
            </body></html>"#
        );
        let res = extract_html(&html, "https://example.com/zh/doc", None);
        assert!(res.useful);
        assert_eq!(res.title, "深度测试 \u{201C}UTF-8\u{201D}");
        assert!(!res.content.contains("SVG noise"));
        assert!(res.content.contains("````md\n```\nnested fence\n```\n````"));
        assert!(res.content.contains("- Outer"));
        assert!(res.content.contains("  - Inner item"));
    }

    #[test]
    fn handles_header_inside_main_without_recursive_stack_overflow() {
        let body = "This paragraph contains substantial technical prose for the article body. ".repeat(10);
        let html = format!(
            concat!(
                "<!doctype html><html><head><title>Header Test</title></head><body>",
                "<main>",
                "<header>",
                "<h1><a href=\"#top\">Article Heading</a></h1>",
                "<p>Subtitle deck summary.</p>",
                "<nav><a href=\"/\">Home</a> <a href=\"/docs\">Docs</a></nav>",
                "</header>",
                "<header><h4><a href=\"#sec\">Section Four</a></h4><p>Short deck.</p></header>",
                "<header><a href=\"/p1\">BannerOne</a> <a href=\"/p2\">BannerTwo</a> <a href=\"/p3\">BannerThree</a></header>",
                "<header><div role=\"navigation\"><h4>Reference directory</h4></div><a href=\"/r1\">RefLink</a></header>",
                "<header><h1 hidden>HiddenTitle</h1><a href=\"/h1\">HiddenLinkA</a> <a href=\"/h2\">HiddenLinkB</a></header>",
                "<p>{}</p>",
                "</main></body></html>"
            ),
            body
        );
        let res = extract_html(&html, "https://example.com/article", None);
        assert!(res.useful);
        assert!(res.content.contains("Article Heading"));
        assert!(res.content.contains("Subtitle deck summary."));
        assert!(res.content.contains("Section Four"));
        assert!(res.content.contains("Short deck."));
        assert!(!res.content.contains("[Home](https://example.com/)"));
        assert!(!res.content.contains("BannerOne"));
        assert!(!res.content.contains("RefLink"));
        assert!(!res.content.contains("HiddenLinkA"));
    }

    #[test]
    fn marks_html_unsuccessful_when_render_depth_cap_is_reached() {
        let intro = "Substantial introductory technical paragraph text for testing depth caps. ".repeat(14);
        let deep_open = "<div>".repeat(130);
        let deep_close = "</div>".repeat(130);
        let html = format!(
            concat!(
                "<!doctype html><html><head><title>Deep</title></head><body>",
                "<main><p>{}</p>{}<p>FINAL_TAIL</p>{}</main></body></html>"
            ),
            intro, deep_open, deep_close
        );
        let res = extract_html(&html, "https://example.com/deep", None);
        assert!(!res.useful, "render depth cap exhaustion must fall back to JS extractor");
    }

    #[test]
    fn closes_previous_table_row_and_cell_when_optional_end_tags_are_omitted() {
        let intro = "Detailed financial overview paragraph with enough prose to pass readability checks. ".repeat(8);
        let html = format!(
            concat!(
                "<!doctype html><html><head><title>Table</title></head><body><main>",
                "<p>{}</p>",
                "<table><tr><th>Metric<th>Value<tr><td>Revenue<td>$100<tr><td>Expenses<td>$70</table>",
                "</main></body></html>"
            ),
            intro
        );
        let res = extract_html(&html, "https://example.com/table", None);
        assert!(res.useful);
        assert!(res.content.contains("| Metric | Value |"));
        assert!(res.content.contains("| Revenue | $100 |"));
        assert!(res.content.contains("| Expenses | $70 |"));
    }

    #[test]
    fn preserves_leading_whitespace_inside_inline_buffers_and_trims_block_edges() {
        let filler = "Detailed technical documentation paragraph with sufficient content. ".repeat(10);
        let html = format!(
            concat!(
                "<!doctype html><html><head><title>Inline</title></head><body><main>",
                "<p><strong> Lead</strong> start.</p>",
                "<p>Alpha<strong> beta</strong> gamma and Alpha<a href=\"/x\"> beta</a> gamma.</p>",
                "<p>Nest<strong><em> deep</em></strong> end, Alpha<code> code</code> tail, ",
                "Gap<strong> </strong>keep.</p>",
                "<p>{}</p></main></body></html>"
            ),
            filler
        );
        let res = extract_html(&html, "https://example.com/inline", None);
        assert!(res.useful);
        assert!(res.content.starts_with("**Lead** start."));
        assert!(res.content.contains("Alpha **beta** gamma"));
        assert!(res.content.contains("Alpha [beta](https://example.com/x) gamma."));
        assert!(res.content.contains("Nest ***deep*** end"));
        assert!(res.content.contains("Alpha `code` tail"));
        assert!(res.content.contains("Gap keep."));
    }

    #[test]
    fn preserves_table_columns_across_rowspan_and_colspan() {
        let intro = "Regional quarterly financial breakdown with spanning cells. ".repeat(10);
        let html = format!(
            concat!(
                "<!doctype html><html><head><title>Spans</title></head><body><main>",
                "<p>{}</p>",
                "<table>",
                "<thead><tr><th>Region</th><th colspan=\"2\">Performance</th></tr></thead>",
                "<tbody>",
                "<tr><td rowspan=\"2\">Europe</td><td>Q1</td><td>$100</td></tr>",
                "<tr><td>Q2</td><td>$200</td></tr>",
                "</tbody></table></main></body></html>"
            ),
            intro
        );
        let res = extract_html(&html, "https://example.com/spans", None);
        assert!(res.useful);
        assert!(res.content.contains("| Region | Performance |  |"));
        assert!(res.content.contains("| Europe | Q1 | $100 |"));
        assert!(res.content.contains("\n|  | Q2 | $200 |"));
        assert!(!res.content.contains("\n| Q2 | $200 |"));

        // Wide DataFrame-style table (>128 explicit columns) must preserve every column without truncation.
        let mut wide_headers = String::from("<th>Index</th>");
        let mut wide_vals = String::from("<td>MetricA</td>");
        for col in 1..=132 {
            wide_headers.push_str(&format!("<th>D{col}</th>"));
            wide_vals.push_str(&format!("<td>V{col}</td>"));
        }
        let wide_html = format!(
            concat!(
                "<!doctype html><html><head><title>Wide</title></head><body><main>",
                "<p>{}</p><table><tr>{}</tr><tr>{}</tr></table></main></body></html>"
            ),
            intro, wide_headers, wide_vals
        );
        let wide_res = extract_html(&wide_html, "https://example.com/wide", None);
        assert!(wide_res.useful);
        assert!(wide_res.content.contains("D132"));
        assert!(wide_res.content.contains("V132"));

        // Adversarial oversized colspan must fall back instead of truncating silently.
        let overflow_html = format!(
            concat!(
                "<!doctype html><html><head><title>Overflow</title></head><body><main>",
                "<p>{}</p><table><tr><td colspan=\"500\">Huge</td><td>Tail</td></tr></table>",
                "</main></body></html>"
            ),
            intro
        );
        assert!(!extract_html(&overflow_html, "https://example.com/overflow", None).useful);
    }

    #[test]
    fn skips_nested_template_subtrees_completely() {
        let prose = "Published documentation article with accurate current pricing details. ".repeat(12);
        let html = format!(
            concat!(
                "<!doctype html><html><head><title>Pricing</title></head><body><main><article>",
                "<p>{}</p>",
                "<template><template><p>inner hidden</p></template>",
                "<!-- </template> --><script>var s = \"</template>\";</script>",
                "<p>TEMPLATE_SENTINEL: stale unpublished pricing is $9999.</p></template>",
                "</article></main></body></html>"
            ),
            prose
        );
        let res = extract_html(&html, "https://example.com/pricing", None);
        assert!(res.useful);
        assert!(!res.content.contains("TEMPLATE_SENTINEL"));
        assert!(!res.content.contains("inner hidden"));
    }
}
