//! Clean-room parser, Sugiyama-style layered layout, orthogonal router,
//! and box-drawing renderer for Mermaid `flowchart` / `graph` and `stateDiagram`.

use std::collections::{HashMap, HashSet};

use metis_tui_render::display_width;

use super::canvas::{ArrowHead, CellRole, DiagramCanvas, LineStyle, MermaidArt, NodeShape, normalize_label};
use super::{DiagramKind, Direction, MermaidConfig, MermaidError};

#[derive(Clone, Debug)]
struct FlowNode {
    lines: Vec<String>,
    shape: NodeShape,
    subgraph: Option<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EdgeEnd {
    None,
    Arrow,
    Circle,
    Cross,
}

#[derive(Clone, Debug)]
struct FlowEdge {
    from: usize,
    to: usize,
    label: Option<String>,
    style: LineStyle,
    start_end: EdgeEnd,
    target_end: EdgeEnd,
}

#[derive(Clone, Debug)]
struct Subgraph {
    title: String,
    parent: Option<usize>,
    members: Vec<usize>,
}

#[derive(Default)]
struct FlowGraph {
    direction: Direction,
    nodes: Vec<FlowNode>,
    node_map: HashMap<String, usize>,
    edges: Vec<FlowEdge>,
    subgraphs: Vec<Subgraph>,
    warnings: Vec<String>,
    star_counter: usize,
}

impl FlowGraph {
    fn ensure_node(&mut self, id: &str, label: Option<Vec<String>>, shape: Option<NodeShape>, sg: Option<usize>) -> usize {
        if let Some(&idx) = self.node_map.get(id) {
            if let Some(lines) = label {
                self.nodes[idx].lines = lines;
            }
            if let Some(sh) = shape {
                self.nodes[idx].shape = sh;
            }
            if self.nodes[idx].subgraph.is_none() && sg.is_some() {
                self.nodes[idx].subgraph = sg;
                if let Some(sg_idx) = sg
                    && !self.subgraphs[sg_idx].members.contains(&idx)
                {
                    self.subgraphs[sg_idx].members.push(idx);
                }
            }
            return idx;
        }
        let idx = self.nodes.len();
        let lines = label.unwrap_or_else(|| vec![id.to_string()]);
        self.nodes.push(FlowNode {
            lines,
            shape: shape.unwrap_or(NodeShape::Rect),
            subgraph: sg,
        });
        self.node_map.insert(id.to_string(), idx);
        if let Some(sg_idx) = sg {
            self.subgraphs[sg_idx].members.push(idx);
        }
        idx
    }

    fn alloc_star_node(&mut self, sg: Option<usize>) -> usize {
        let id = format!("__star_{}", self.star_counter);
        self.star_counter += 1;
        self.ensure_node(&id, Some(vec!["●".to_string()]), Some(NodeShape::StartEnd), sg)
    }
}

/// Render a `flowchart`, `graph`, or `stateDiagram` Mermaid source.
pub fn render(
    source: &str,
    kind: DiagramKind,
    config: &MermaidConfig,
) -> Result<MermaidArt, MermaidError> {
    let mut graph = match kind {
        DiagramKind::State => parse_state_diagram(source)?,
        _ => parse_flowchart(source)?,
    };
    if let Some(dir) = config.direction {
        graph.direction = dir;
    }
    if graph.nodes.is_empty() {
        return Err(MermaidError::EmptyDiagram);
    }
    Ok(layout_and_draw(&graph, kind, config))
}

// ---------------------------------------------------------------------------
// Flowchart / Graph Parser
// ---------------------------------------------------------------------------

fn strip_comment(line: &str) -> &str {
    let mut in_quote = false;
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            in_quote = !in_quote;
        } else if !in_quote && i + 1 < bytes.len() && bytes[i] == b'%' && bytes[i + 1] == b'%' {
            return &line[..i];
        }
        i += 1;
    }
    line
}

fn split_statements(line: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut in_quote = false;
    let mut bracket_depth = 0usize;
    for (idx, ch) in line.char_indices() {
        match ch {
            '"' => in_quote = !in_quote,
            '[' | '(' | '{' if !in_quote => bracket_depth += 1,
            ']' | ')' | '}' if !in_quote => bracket_depth = bracket_depth.saturating_sub(1),
            ';' if !in_quote && bracket_depth == 0 => {
                let piece = line[start..idx].trim();
                if !piece.is_empty() {
                    out.push(piece);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    let tail = line[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

fn parse_flowchart(source: &str) -> Result<FlowGraph, MermaidError> {
    let mut graph = FlowGraph::default();
    let mut lines = source.lines().map(strip_comment).map(str::trim).filter(|l| !l.is_empty());

    let Some(header) = lines.next() else {
        return Err(MermaidError::EmptyDiagram);
    };
    let mut hparts = header.split_whitespace();
    let kw = hparts.next().unwrap_or("").to_ascii_lowercase();
    if kw != "flowchart" && kw != "graph" {
        return Err(MermaidError::InvalidHeader(header.to_string()));
    }
    if let Some(dir_tok) = hparts.next() {
        let cleaned = dir_tok.trim_end_matches(';');
        if let Some(dir) = Direction::parse(cleaned) {
            graph.direction = dir;
        } else {
            graph.warnings.push(format!("unknown flowchart direction `{cleaned}`"));
        }
    }

    let mut sg_stack: Vec<usize> = Vec::new();

    for raw_line in lines {
        for stmt in split_statements(raw_line) {
            let lower = stmt.to_ascii_lowercase();
            if lower == "end" {
                sg_stack.pop();
                continue;
            }
            if let Some(rest) = strip_ci_word(stmt, "subgraph") {
                let title = parse_subgraph_title(rest, graph.subgraphs.len());
                let parent = sg_stack.last().copied();
                let sg_idx = graph.subgraphs.len();
                graph.subgraphs.push(Subgraph {
                    title,
                    parent,
                    members: Vec::new(),
                });
                sg_stack.push(sg_idx);
                continue;
            }
            if let Some(rest) = strip_ci_word(stmt, "direction") {
                if sg_stack.is_empty()
                    && let Some(dir) = Direction::parse(rest.trim())
                {
                    graph.direction = dir;
                }
                continue;
            }
            // Ignore styling / link / click metadata statements cleanly.
            if strip_ci_word(stmt, "classdef").is_some()
                || strip_ci_word(stmt, "class").is_some()
                || strip_ci_word(stmt, "style").is_some()
                || strip_ci_word(stmt, "linkstyle").is_some()
                || strip_ci_word(stmt, "click").is_some()
            {
                continue;
            }

            let cur_sg = sg_stack.last().copied();
            if !parse_flow_statement(&mut graph, stmt, cur_sg) {
                graph.warnings.push(format!("unrecognized flowchart statement `{stmt}`"));
            }
        }
    }
    if !sg_stack.is_empty() {
        graph.warnings.push("unclosed subgraph block".to_string());
    }
    Ok(graph)
}

fn strip_ci_word<'a>(s: &'a str, word: &str) -> Option<&'a str> {
    if s.len() < word.len() {
        return None;
    }
    let (head, tail) = s.split_at(word.len());
    if !head.eq_ignore_ascii_case(word) {
        return None;
    }
    if tail.is_empty() || tail.starts_with(char::is_whitespace) {
        Some(tail.trim())
    } else {
        None
    }
}

fn parse_subgraph_title(rest: &str, idx: usize) -> String {
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        return format!("subgraph_{idx}");
    }
    // `subgraph id [Title]`
    if let Some(bracket_pos) = trimmed.find('[')
        && trimmed.ends_with(']')
    {
        let raw_title = &trimmed[bracket_pos + 1..trimmed.len() - 1];
        return normalize_label(raw_title).join(" ");
    }
    normalize_label(trimmed).join(" ")
}

#[derive(Clone, Debug)]
struct ParsedEdgeOp {
    style: LineStyle,
    start_end: EdgeEnd,
    target_end: EdgeEnd,
    label: Option<String>,
}

fn parse_flow_statement(graph: &mut FlowGraph, stmt: &str, sg: Option<usize>) -> bool {
    let mut pos = 0usize;
    let Some(mut left_group) = parse_node_group(graph, stmt, &mut pos, sg) else {
        return false;
    };
    let mut parsed_any_edge = false;
    loop {
        skip_ws(stmt, &mut pos);
        if pos >= stmt.len() {
            break;
        }
        let Some(op) = parse_edge_op(stmt, &mut pos) else {
            return parsed_any_edge || pos >= stmt.len();
        };
        skip_ws(stmt, &mut pos);
        let Some(right_group) = parse_node_group(graph, stmt, &mut pos, sg) else {
            return false;
        };
        for &from in &left_group {
            for &to in &right_group {
                graph.edges.push(FlowEdge {
                    from,
                    to,
                    label: op.label.clone(),
                    style: op.style,
                    start_end: op.start_end,
                    target_end: op.target_end,
                });
            }
        }
        left_group = right_group;
        parsed_any_edge = true;
    }
    true
}

fn skip_ws(s: &str, pos: &mut usize) {
    while *pos < s.len() {
        let ch = s[*pos..].chars().next().unwrap();
        if ch.is_whitespace() {
            *pos += ch.len_utf8();
        } else {
            break;
        }
    }
}

fn parse_node_group(graph: &mut FlowGraph, s: &str, pos: &mut usize, sg: Option<usize>) -> Option<Vec<usize>> {
    let mut group = Vec::new();
    let first = parse_node_atom(graph, s, pos, sg)?;
    group.push(first);
    loop {
        let saved = *pos;
        skip_ws(s, pos);
        if s[*pos..].starts_with('&') {
            *pos += 1;
            skip_ws(s, pos);
            if let Some(next) = parse_node_atom(graph, s, pos, sg) {
                group.push(next);
                continue;
            }
            *pos = saved;
            break;
        }
        *pos = saved;
        break;
    }
    Some(group)
}

fn is_id_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.')
}

fn parse_node_atom(graph: &mut FlowGraph, s: &str, pos: &mut usize, sg: Option<usize>) -> Option<usize> {
    skip_ws(s, pos);
    let start = *pos;
    while *pos < s.len() {
        let ch = s[*pos..].chars().next()?;
        // Stop before edge starts like `-->`, `---`, `-.`, `==`, `<--`, or shape delimiters.
        if !is_id_char(ch) {
            break;
        }
        if ch == '-' {
            let rest = &s[*pos..];
            if rest.starts_with("--") || rest.starts_with("-.") || rest.starts_with("->") {
                break;
            }
        }
        *pos += ch.len_utf8();
    }
    let id = s[start..*pos].trim();
    if id.is_empty() {
        return None;
    }

    // Check optional node shape + label immediately following ID.
    let (shape, label) = parse_node_shape(s, pos);

    // Skip optional `:::className` suffix.
    if s[*pos..].starts_with(":::") {
        *pos += 3;
        while *pos < s.len() {
            let ch = s[*pos..].chars().next().unwrap();
            if is_id_char(ch) {
                *pos += ch.len_utf8();
            } else {
                break;
            }
        }
    }

    Some(graph.ensure_node(id, label, shape, sg))
}

fn parse_node_shape(s: &str, pos: &mut usize) -> (Option<NodeShape>, Option<Vec<String>>) {
    let rest = &s[*pos..];
    let specs: &[(&str, &str, NodeShape)] = &[
        ("(((", ")))", NodeShape::Circle),
        ("((", "))", NodeShape::Circle),
        ("([", "])", NodeShape::Stadium),
        ("[[", "]]", NodeShape::Subroutine),
        ("[(", ")]", NodeShape::Cylinder),
        ("{{", "}}", NodeShape::Hexagon),
        ("[/", "/]", NodeShape::Parallelogram),
        ("[\\", "\\]", NodeShape::Parallelogram),
        ("[", "]", NodeShape::Rect),
        ("(", ")", NodeShape::Rounded),
        ("{", "}", NodeShape::Diamond),
        (">", "]", NodeShape::Asymmetric),
    ];
    for &(open, close, shape) in specs {
        if let Some(after_open) = rest.strip_prefix(open)
            && let Some(end_rel) = find_closing_delim(after_open, close)
        {
            let raw = &after_open[..end_rel];
            *pos += open.len() + end_rel + close.len();
            return (Some(shape), Some(normalize_label(raw)));
        }
    }
    (None, None)
}

fn find_closing_delim(s: &str, close: &str) -> Option<usize> {
    let mut in_quote = false;
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            in_quote = !in_quote;
            i += 1;
            continue;
        }
        if !in_quote && s[i..].starts_with(close) {
            return Some(i);
        }
        let ch = s[i..].chars().next()?;
        i += ch.len_utf8();
    }
    None
}

fn parse_edge_op(s: &str, pos: &mut usize) -> Option<ParsedEdgeOp> {
    let rest = &s[*pos..];

    // Check inline-labeled edges first: `-- label -->`, `-. label .->`, `== label ==>`
    if let Some((op, consumed)) = parse_inline_labeled_edge(rest) {
        *pos += consumed;
        return Some(op);
    }

    // Standard edge operators (ordered longest first).
    let ops: &[(&str, LineStyle, EdgeEnd, EdgeEnd)] = &[
        ("<-.->", LineStyle::Dashed, EdgeEnd::Arrow, EdgeEnd::Arrow),
        ("<-->", LineStyle::Solid, EdgeEnd::Arrow, EdgeEnd::Arrow),
        ("<==>", LineStyle::Thick, EdgeEnd::Arrow, EdgeEnd::Arrow),
        ("o--o", LineStyle::Solid, EdgeEnd::Circle, EdgeEnd::Circle),
        ("x--x", LineStyle::Solid, EdgeEnd::Cross, EdgeEnd::Cross),
        ("-.->", LineStyle::Dashed, EdgeEnd::None, EdgeEnd::Arrow),
        ("-..->", LineStyle::Dashed, EdgeEnd::None, EdgeEnd::Arrow),
        ("-.o", LineStyle::Dashed, EdgeEnd::None, EdgeEnd::Circle),
        ("-.x", LineStyle::Dashed, EdgeEnd::None, EdgeEnd::Cross),
        ("-.-", LineStyle::Dashed, EdgeEnd::None, EdgeEnd::None),
        ("--->", LineStyle::Solid, EdgeEnd::None, EdgeEnd::Arrow),
        ("-->", LineStyle::Solid, EdgeEnd::None, EdgeEnd::Arrow),
        ("->", LineStyle::Solid, EdgeEnd::None, EdgeEnd::Arrow),
        ("----", LineStyle::Solid, EdgeEnd::None, EdgeEnd::None),
        ("---", LineStyle::Solid, EdgeEnd::None, EdgeEnd::None),
        ("--o", LineStyle::Solid, EdgeEnd::None, EdgeEnd::Circle),
        ("--x", LineStyle::Solid, EdgeEnd::None, EdgeEnd::Cross),
        ("===>", LineStyle::Thick, EdgeEnd::None, EdgeEnd::Arrow),
        ("==>", LineStyle::Thick, EdgeEnd::None, EdgeEnd::Arrow),
        ("===", LineStyle::Thick, EdgeEnd::None, EdgeEnd::None),
    ];

    for &(tok, style, start_end, target_end) in ops {
        if rest.starts_with(tok) {
            *pos += tok.len();
            let mut label = None;
            let saved = *pos;
            skip_ws(s, pos);
            if s[*pos..].starts_with('|')
                && let Some(end_pipe) = s[*pos + 1..].find('|')
            {
                let raw_label = &s[*pos + 1..*pos + 1 + end_pipe];
                label = Some(normalize_label(raw_label).join(" "));
                *pos += 1 + end_pipe + 1;
            } else {
                *pos = saved;
            }
            return Some(ParsedEdgeOp {
                style,
                start_end,
                target_end,
                label,
            });
        }
    }
    None
}

fn parse_inline_labeled_edge(rest: &str) -> Option<(ParsedEdgeOp, usize)> {
    let patterns: &[(&str, &str, LineStyle, EdgeEnd)] = &[
        ("-- ", " -->", LineStyle::Solid, EdgeEnd::Arrow),
        ("-- ", " ---", LineStyle::Solid, EdgeEnd::None),
        ("-. ", " .->", LineStyle::Dashed, EdgeEnd::Arrow),
        ("-. ", " .-", LineStyle::Dashed, EdgeEnd::None),
        ("== ", " ==>", LineStyle::Thick, EdgeEnd::Arrow),
        ("== ", " ===", LineStyle::Thick, EdgeEnd::None),
    ];
    for &(open, close, style, target_end) in patterns {
        if let Some(after) = rest.strip_prefix(open)
            && let Some(end_idx) = after.find(close)
        {
            let label_text = normalize_label(&after[..end_idx]).join(" ");
            let consumed = open.len() + end_idx + close.len();
            return Some((
                ParsedEdgeOp {
                    style,
                    start_end: EdgeEnd::None,
                    target_end,
                    label: (!label_text.is_empty()).then_some(label_text),
                },
                consumed,
            ));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// State Diagram Parser (reuses flowchart layout & routing!)
// ---------------------------------------------------------------------------

fn parse_state_diagram(source: &str) -> Result<FlowGraph, MermaidError> {
    let mut graph = FlowGraph::default();
    let mut lines = source.lines().map(strip_comment).map(str::trim).filter(|l| !l.is_empty());

    let Some(header) = lines.next() else {
        return Err(MermaidError::EmptyDiagram);
    };
    let h_lower = header.to_ascii_lowercase();
    if !h_lower.starts_with("statediagram") {
        return Err(MermaidError::InvalidHeader(header.to_string()));
    }

    let mut sg_stack: Vec<usize> = Vec::new();
    let mut in_note_block = false;

    for raw_line in lines {
        if in_note_block {
            if raw_line.eq_ignore_ascii_case("end note") {
                in_note_block = false;
            }
            continue;
        }
        if raw_line.to_ascii_lowercase().starts_with("note ") {
            if !raw_line.contains(':') {
                in_note_block = true;
            }
            continue;
        }
        if raw_line == "}" {
            sg_stack.pop();
            continue;
        }
        if let Some(rest) = strip_ci_word(raw_line, "direction") {
            if sg_stack.is_empty()
                && let Some(dir) = Direction::parse(rest.trim())
            {
                graph.direction = dir;
            }
            continue;
        }

        let cur_sg = sg_stack.last().copied();

        // Composite state: `state Active {` or `state "In Flight" as active {`
        if let Some(rest) = strip_ci_word(raw_line, "state") {
            if let Some(before_brace) = rest.strip_suffix('{') {
                let (_, title) = parse_state_alias(before_brace.trim());
                let sg_idx = graph.subgraphs.len();
                graph.subgraphs.push(Subgraph {
                    title,
                    parent: cur_sg,
                    members: Vec::new(),
                });
                sg_stack.push(sg_idx);
                continue;
            }
            // Alias declaration: `state "Waiting for IO" as wait`
            let (id, title) = parse_state_alias(rest);
            graph.ensure_node(&id, Some(normalize_label(&title)), Some(NodeShape::Rounded), cur_sg);
            continue;
        }

        // Transition: `A --> B : event`
        if let Some(arrow_pos) = raw_line.find("-->") {
            let lhs = raw_line[..arrow_pos].trim();
            let rhs_all = raw_line[arrow_pos + 3..].trim();
            let (rhs, label) = match rhs_all.find(':') {
                Some(c) => (rhs_all[..c].trim(), Some(normalize_label(&rhs_all[c + 1..]).join(" "))),
                None => (rhs_all, None),
            };
            let from = if lhs == "[*]" {
                graph.alloc_star_node(cur_sg)
            } else {
                graph.ensure_node(lhs, None, Some(NodeShape::Rounded), cur_sg)
            };
            let to = if rhs == "[*]" {
                graph.alloc_star_node(cur_sg)
            } else {
                graph.ensure_node(rhs, None, Some(NodeShape::Rounded), cur_sg)
            };
            graph.edges.push(FlowEdge {
                from,
                to,
                label: label.filter(|l| !l.is_empty()),
                style: LineStyle::Solid,
                start_end: EdgeEnd::None,
                target_end: EdgeEnd::Arrow,
            });
            continue;
        }

        // State description: `Idle : Waiting`
        if let Some(colon) = raw_line.find(':') {
            let id = raw_line[..colon].trim();
            let desc = raw_line[colon + 1..].trim();
            if !id.is_empty() && !id.contains(char::is_whitespace) {
                let mut lines_vec = vec![id.to_string()];
                if !desc.is_empty() {
                    lines_vec.extend(normalize_label(desc));
                }
                graph.ensure_node(id, Some(lines_vec), Some(NodeShape::Rounded), cur_sg);
            }
        }
    }

    Ok(graph)
}

fn parse_state_alias(s: &str) -> (String, String) {
    if let Some(as_pos) = s.to_ascii_lowercase().rfind(" as ") {
        let label = s[..as_pos].trim().trim_matches('"').to_string();
        let id = s[as_pos + 4..].trim().to_string();
        return (id, label);
    }
    let clean = s.trim_matches('"').to_string();
    (clean.clone(), clean)
}

// ---------------------------------------------------------------------------
// Layered Layout + Orthogonal Routing
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
struct NodeBox {
    x: usize,
    y: usize,
    w: usize,
    h: usize,
}

impl NodeBox {
    fn cx(self) -> usize {
        self.x + self.w / 2
    }
    fn cy(self) -> usize {
        self.y + self.h / 2
    }
    fn right(self) -> usize {
        self.x + self.w - 1
    }
    fn bottom(self) -> usize {
        self.y + self.h - 1
    }
}

fn assign_layers(graph: &FlowGraph) -> Vec<usize> {
    let n = graph.nodes.len();
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
    for e in &graph.edges {
        if e.from != e.to && !adj[e.from].contains(&e.to) {
            adj[e.from].push(e.to);
        }
    }

    // DFS cycle-breaking to obtain a DAG edge set for layering.
    let mut state = vec![0u8; n]; // 0=unvisited, 1=active, 2=done
    let mut dag_edges: Vec<(usize, usize)> = Vec::new();
    for start in 0..n {
        if state[start] != 0 {
            continue;
        }
        let mut stack: Vec<(usize, usize)> = vec![(start, 0)];
        state[start] = 1;
        while let Some((u, idx)) = stack.last_mut() {
            let u_val = *u;
            if *idx < adj[u_val].len() {
                let v = adj[u_val][*idx];
                *idx += 1;
                if state[v] == 0 {
                    dag_edges.push((u_val, v));
                    state[v] = 1;
                    stack.push((v, 0));
                } else if state[v] == 2 {
                    dag_edges.push((u_val, v));
                }
                // Back-edge (state[v] == 1) omitted from DAG layering.
            } else {
                state[u_val] = 2;
                stack.pop();
            }
        }
    }

    // Longest-path rank assignment via Bellman-Ford relaxation over DAG edges.
    let mut rank = vec![0usize; n];
    for _ in 0..n {
        let mut changed = false;
        for &(u, v) in &dag_edges {
            if rank[v] < rank[u] + 1 {
                rank[v] = rank[u] + 1;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    rank
}

fn order_layers(graph: &FlowGraph, ranks: &[usize]) -> Vec<Vec<usize>> {
    let max_rank = ranks.iter().copied().max().unwrap_or(0);
    let mut layers: Vec<Vec<usize>> = vec![Vec::new(); max_rank + 1];
    for (idx, &r) in ranks.iter().enumerate() {
        layers[r].push(idx);
    }

    // Group nodes sharing a subgraph together initially.
    for layer in &mut layers {
        layer.sort_by_key(|&n| (graph.nodes[n].subgraph.unwrap_or(usize::MAX), n));
    }

    // Build parent/child maps for 2-pass barycenter crossing reduction.
    let mut parents: Vec<Vec<usize>> = vec![Vec::new(); graph.nodes.len()];
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); graph.nodes.len()];
    for e in &graph.edges {
        if e.from != e.to {
            parents[e.to].push(e.from);
            children[e.from].push(e.to);
        }
    }

    for _ in 0..2 {
        // Top-down sweep
        for r in 1..layers.len() {
            let pos_map: HashMap<usize, usize> = layers[r - 1]
                .iter()
                .enumerate()
                .map(|(i, &n)| (n, i))
                .collect();
            layers[r].sort_by(|&a, &b| {
                let sa = graph.nodes[a].subgraph.unwrap_or(usize::MAX);
                let sb = graph.nodes[b].subgraph.unwrap_or(usize::MAX);
                sa.cmp(&sb).then_with(|| {
                    let ba = barycenter(&parents[a], &pos_map);
                    let bb = barycenter(&parents[b], &pos_map);
                    ba.total_cmp(&bb).then_with(|| a.cmp(&b))
                })
            });
        }
        // Bottom-up sweep
        for r in (0..layers.len().saturating_sub(1)).rev() {
            let pos_map: HashMap<usize, usize> = layers[r + 1]
                .iter()
                .enumerate()
                .map(|(i, &n)| (n, i))
                .collect();
            layers[r].sort_by(|&a, &b| {
                let sa = graph.nodes[a].subgraph.unwrap_or(usize::MAX);
                let sb = graph.nodes[b].subgraph.unwrap_or(usize::MAX);
                sa.cmp(&sb).then_with(|| {
                    let ba = barycenter(&children[a], &pos_map);
                    let bb = barycenter(&children[b], &pos_map);
                    ba.total_cmp(&bb).then_with(|| a.cmp(&b))
                })
            });
        }
    }

    layers
}

fn barycenter(neighbors: &[usize], pos_map: &HashMap<usize, usize>) -> f64 {
    let mut sum = 0usize;
    let mut count = 0usize;
    for n in neighbors {
        if let Some(&p) = pos_map.get(n) {
            sum += p;
            count += 1;
        }
    }
    if count == 0 {
        f64::MAX
    } else {
        (sum as f64) / (count as f64)
    }
}

fn node_dimensions(node: &FlowNode) -> (usize, usize) {
    if node.shape == NodeShape::StartEnd {
        return (5, 3);
    }
    let max_text_w = node.lines.iter().map(|l| display_width(l)).max().unwrap_or(1);
    let w = (max_text_w + 4).max(5);
    let h = node.lines.len().max(1) + 2;
    (w, h)
}

fn layout_and_draw(graph: &FlowGraph, kind: DiagramKind, config: &MermaidConfig) -> MermaidArt {
    let ranks = assign_layers(graph);
    let mut layers = order_layers(graph, &ranks);
    let horizontal = matches!(graph.direction, Direction::Lr | Direction::Rl);
    if matches!(graph.direction, Direction::Bt | Direction::Rl) {
        layers.reverse();
    }

    let dims: Vec<(usize, usize)> = graph.nodes.iter().map(node_dimensions).collect();
    let has_subgraphs = !graph.subgraphs.is_empty();
    let margin_x = if has_subgraphs { 3 } else { 0 };
    let margin_y = if has_subgraphs { 2 } else { 0 };

    // Extra gap between layers so edge labels and orthogonal gutters fit cleanly.
    let max_label_w = graph
        .edges
        .iter()
        .filter_map(|e| e.label.as_deref())
        .map(display_width)
        .max()
        .unwrap_or(0);
    let gap_x = if horizontal {
        config.padding_x.max(4).max(max_label_w + 4)
    } else {
        config.padding_x.max(3)
    };
    let gap_y = if horizontal {
        config.padding_y.max(2)
    } else {
        config.padding_y.max(3)
    };

    let mut boxes = vec![NodeBox { x: 0, y: 0, w: 0, h: 0 }; graph.nodes.len()];

    if !horizontal {
        // Vertical layout (TD / TB / BT): layers stacked top-to-bottom.
        let layer_widths: Vec<usize> = layers
            .iter()
            .map(|layer| {
                let sum: usize = layer.iter().map(|&n| dims[n].0).sum();
                sum + layer.len().saturating_sub(1) * gap_x
            })
            .collect();
        let total_w = layer_widths.iter().copied().max().unwrap_or(0);
        let mut cur_y = margin_y;
        for (l_idx, layer) in layers.iter().enumerate() {
            // Add vertical spacing when subgraph ownership changes between layers.
            if has_subgraphs && l_idx > 0 && layer_subgraph_differs(graph, &layers[l_idx - 1], layer) {
                cur_y += 2;
            }
            let layer_h = layer.iter().map(|&n| dims[n].1).max().unwrap_or(3);
            let mut cur_x = margin_x + (total_w.saturating_sub(layer_widths[l_idx])) / 2;
            for &n in layer {
                let (w, h) = dims[n];
                let dy = (layer_h - h) / 2;
                boxes[n] = NodeBox {
                    x: cur_x,
                    y: cur_y + dy,
                    w,
                    h,
                };
                cur_x += w + gap_x;
            }
            cur_y += layer_h + gap_y;
        }
    } else {
        // Horizontal layout (LR / RL): layers placed left-to-right.
        let layer_heights: Vec<usize> = layers
            .iter()
            .map(|layer| {
                let sum: usize = layer.iter().map(|&n| dims[n].1).sum();
                sum + layer.len().saturating_sub(1) * gap_y
            })
            .collect();
        let total_h = layer_heights.iter().copied().max().unwrap_or(0);
        let mut cur_x = margin_x;
        for (l_idx, layer) in layers.iter().enumerate() {
            if has_subgraphs && l_idx > 0 && layer_subgraph_differs(graph, &layers[l_idx - 1], layer) {
                cur_x += 3;
            }
            let layer_w = layer.iter().map(|&n| dims[n].0).max().unwrap_or(5);
            let mut cur_y = margin_y + (total_h.saturating_sub(layer_heights[l_idx])) / 2;
            for &n in layer {
                let (w, h) = dims[n];
                let dx = (layer_w - w) / 2;
                boxes[n] = NodeBox {
                    x: cur_x + dx,
                    y: cur_y,
                    w,
                    h,
                };
                cur_y += h + gap_y;
            }
            cur_x += layer_w + gap_x;
        }
    }

    let max_x = boxes.iter().map(|b| b.x + b.w).max().unwrap_or(1);
    let max_y = boxes.iter().map(|b| b.y + b.h).max().unwrap_or(1);
    let mut canvas = DiagramCanvas::new(max_x + 4, max_y + 4, config.use_ascii);

    // 1. Draw subgraph frames first (outermost to innermost) so nodes and edges sit cleanly inside.
    for sg_idx in 0..graph.subgraphs.len() {
        let members = collect_subgraph_members(graph, sg_idx);
        if members.is_empty() {
            continue;
        }
        let min_x = members.iter().map(|&n| boxes[n].x).min().unwrap_or(0);
        let min_y = members.iter().map(|&n| boxes[n].y).min().unwrap_or(0);
        let mx_x = members.iter().map(|&n| boxes[n].x + boxes[n].w).max().unwrap_or(1);
        let mx_y = members.iter().map(|&n| boxes[n].y + boxes[n].h).max().unwrap_or(1);
        let depth_pad = subgraph_depth(graph, sg_idx);
        let pad_x = 2 + depth_pad;
        let pad_y = 1 + depth_pad;
        let fx = min_x.saturating_sub(pad_x);
        let fy = min_y.saturating_sub(pad_y + 1);
        let title_w = display_width(&graph.subgraphs[sg_idx].title) + 6;
        let fw = (mx_x + pad_x).saturating_sub(fx).max(title_w);
        let fh = (mx_y + pad_y).saturating_sub(fy).max(4);
        canvas.draw_frame(
            fx,
            fy,
            fw,
            fh,
            false,
            LineStyle::Dashed,
            CellRole::SubgraphBorder,
            Some(&graph.subgraphs[sg_idx].title),
        );
    }

    // 2. Draw all node boxes.
    for (idx, node) in graph.nodes.iter().enumerate() {
        let b = boxes[idx];
        canvas.draw_node(b.x, b.y, b.w, b.h, node.shape, &node.lines);
    }

    // 3. Draw all edges orthogonally + place edge labels without collisions.
    let mut outer_right = max_x + 2;
    let mut outer_bottom = max_y + 2;
    let mut label_queue: Vec<(usize, usize, String)> = Vec::new();

    // Map each node to its visual layer index.
    let mut visual_layer = vec![0usize; graph.nodes.len()];
    for (li, layer) in layers.iter().enumerate() {
        for &n in layer {
            visual_layer[n] = li;
        }
    }

    for (edge_idx, edge) in graph.edges.iter().enumerate() {
        let a = boxes[edge.from];
        let b = boxes[edge.to];
        let routed = if edge.from == edge.to {
            // Self-loop on right side of node.
            let sx = a.right() + 1;
            let sy = a.cy();
            let lx = sx + 2;
            let ly = a.bottom() + 1;
            RoutedEdge {
                points: vec![(sx, sy), (lx, sy), (lx, ly), (a.cx(), ly), (a.cx(), a.bottom() + 1)],
                start_head: end_to_arrow(edge.start_end, ArrowHead::Left),
                target_head: end_to_arrow(edge.target_end, ArrowHead::Up),
                label_pos: (lx + 1, (sy + ly) / 2),
            }
        } else if !horizontal {
            route_vertical_edge(a, b, visual_layer[edge.from], visual_layer[edge.to], edge_idx, &mut outer_right, edge)
        } else {
            route_horizontal_edge(a, b, visual_layer[edge.from], visual_layer[edge.to], edge_idx, &mut outer_bottom, edge)
        };

        canvas.draw_polyline(&routed.points, edge.style, CellRole::Edge, routed.start_head, routed.target_head);
        if let Some(lbl) = &edge.label {
            label_queue.push((routed.label_pos.0, routed.label_pos.1, lbl.clone()));
        }
    }

    for (lx, ly, lbl) in label_queue {
        canvas.draw_edge_label(lx, ly, &lbl);
    }

    canvas.to_art(kind, graph.warnings.clone())
}

struct RoutedEdge {
    points: Vec<(usize, usize)>,
    start_head: Option<ArrowHead>,
    target_head: Option<ArrowHead>,
    label_pos: (usize, usize),
}

fn route_vertical_edge(
    a: NodeBox,
    b: NodeBox,
    la: usize,
    lb: usize,
    edge_idx: usize,
    outer_right: &mut usize,
    edge: &FlowEdge,
) -> RoutedEdge {
    if lb == la + 1 {
        let sx = a.cx();
        let sy = a.bottom() + 1;
        let tx = b.cx();
        let ty = b.y.saturating_sub(1);
        let mid_y = if sy <= ty { (sy + ty) / 2 } else { sy };
        let points = if sx == tx {
            vec![(sx, sy), (tx, ty)]
        } else {
            vec![(sx, sy), (sx, mid_y), (tx, mid_y), (tx, ty)]
        };
        RoutedEdge {
            points,
            start_head: end_to_arrow(edge.start_end, ArrowHead::Up),
            target_head: end_to_arrow(edge.target_end, ArrowHead::Down),
            label_pos: ((sx + tx) / 2, mid_y),
        }
    } else if la == lb + 1 {
        let sx = a.cx();
        let sy = a.y.saturating_sub(1);
        let tx = b.cx();
        let ty = b.bottom() + 1;
        let mid_y = (sy + ty) / 2;
        let points = if sx == tx {
            vec![(sx, sy), (tx, ty)]
        } else {
            vec![(sx, sy), (sx, mid_y), (tx, mid_y), (tx, ty)]
        };
        RoutedEdge {
            points,
            start_head: end_to_arrow(edge.start_end, ArrowHead::Down),
            target_head: end_to_arrow(edge.target_end, ArrowHead::Up),
            label_pos: ((sx + tx) / 2, mid_y),
        }
    } else {
        let lane_x = *outer_right + (edge_idx % 4) * 2;
        *outer_right = (*outer_right).max(lane_x + 2);
        let sx = a.right() + 1;
        let sy = a.cy();
        let tx = b.right() + 1;
        let ty = b.cy();
        RoutedEdge {
            points: vec![(sx, sy), (lane_x, sy), (lane_x, ty), (tx, ty)],
            start_head: end_to_arrow(edge.start_end, ArrowHead::Left),
            target_head: end_to_arrow(edge.target_end, ArrowHead::Left),
            label_pos: (lane_x, (sy + ty) / 2),
        }
    }
}

fn route_horizontal_edge(
    a: NodeBox,
    b: NodeBox,
    la: usize,
    lb: usize,
    edge_idx: usize,
    outer_bottom: &mut usize,
    edge: &FlowEdge,
) -> RoutedEdge {
    if lb == la + 1 {
        let sx = a.right() + 1;
        let sy = a.cy();
        let tx = b.x.saturating_sub(1);
        let ty = b.cy();
        let mid_x = if sx <= tx { (sx + tx) / 2 } else { sx };
        let points = if sy == ty {
            vec![(sx, sy), (tx, ty)]
        } else {
            vec![(sx, sy), (mid_x, sy), (mid_x, ty), (tx, ty)]
        };
        RoutedEdge {
            points,
            start_head: end_to_arrow(edge.start_end, ArrowHead::Left),
            target_head: end_to_arrow(edge.target_end, ArrowHead::Right),
            label_pos: (mid_x, (sy + ty) / 2),
        }
    } else if la == lb + 1 {
        let sx = a.x.saturating_sub(1);
        let sy = a.cy();
        let tx = b.right() + 1;
        let ty = b.cy();
        let mid_x = (sx + tx) / 2;
        let points = if sy == ty {
            vec![(sx, sy), (tx, ty)]
        } else {
            vec![(sx, sy), (mid_x, sy), (mid_x, ty), (tx, ty)]
        };
        RoutedEdge {
            points,
            start_head: end_to_arrow(edge.start_end, ArrowHead::Right),
            target_head: end_to_arrow(edge.target_end, ArrowHead::Left),
            label_pos: (mid_x, (sy + ty) / 2),
        }
    } else {
        let lane_y = *outer_bottom + (edge_idx % 4) * 2;
        *outer_bottom = (*outer_bottom).max(lane_y + 2);
        let sx = a.cx();
        let sy = a.bottom() + 1;
        let tx = b.cx();
        let ty = b.bottom() + 1;
        RoutedEdge {
            points: vec![(sx, sy), (sx, lane_y), (tx, lane_y), (tx, ty)],
            start_head: end_to_arrow(edge.start_end, ArrowHead::Up),
            target_head: end_to_arrow(edge.target_end, ArrowHead::Up),
            label_pos: ((sx + tx) / 2, lane_y),
        }
    }
}

fn end_to_arrow(end: EdgeEnd, dir: ArrowHead) -> Option<ArrowHead> {
    match end {
        EdgeEnd::None => None,
        EdgeEnd::Arrow => Some(dir),
        EdgeEnd::Circle => Some(ArrowHead::Circle),
        EdgeEnd::Cross => Some(ArrowHead::Cross),
    }
}

fn layer_subgraph_differs(graph: &FlowGraph, a: &[usize], b: &[usize]) -> bool {
    let sa: HashSet<Option<usize>> = a.iter().map(|&n| graph.nodes[n].subgraph).collect();
    let sb: HashSet<Option<usize>> = b.iter().map(|&n| graph.nodes[n].subgraph).collect();
    sa != sb
}

fn collect_subgraph_members(graph: &FlowGraph, sg_idx: usize) -> Vec<usize> {
    let mut out = graph.subgraphs[sg_idx].members.clone();
    for (child_idx, sg) in graph.subgraphs.iter().enumerate() {
        if sg.parent == Some(sg_idx) {
            out.extend(collect_subgraph_members(graph, child_idx));
        }
    }
    out
}

fn subgraph_depth(graph: &FlowGraph, sg_idx: usize) -> usize {
    let mut max_child = 0usize;
    for (i, sg) in graph.subgraphs.iter().enumerate() {
        if sg.parent == Some(sg_idx) {
            max_child = max_child.max(1 + subgraph_depth(graph, i));
        }
    }
    max_child
}
