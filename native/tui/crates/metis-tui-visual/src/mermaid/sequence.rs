//! Clean-room parser and timeline renderer for Mermaid `sequenceDiagram`.
//! Supports participants, actors, solid/dashed/cross/bi messages, self-messages,
//! notes (`left of`, `right of`, `over`), `autonumber`, `title`, and nested
//! control frames (`loop`, `alt`/`else`, `opt`, `par`/`and`, `critical`/`option`, `break`, `rect`).

use std::collections::HashMap;

use metis_tui_render::display_width;

use super::canvas::{ArrowHead, CellRole, DiagramCanvas, LineStyle, MermaidArt, NodeShape, normalize_label};
use super::{DiagramKind, MermaidConfig, MermaidError};

#[derive(Clone, Debug)]
struct Participant {
    label: Vec<String>,
    is_actor: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SeqArrowKind {
    SolidArrow,
    DashedArrow,
    SolidOpen,
    DashedOpen,
    SolidCross,
    DashedCross,
    BiSolid,
    BiDashed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NoteSide {
    LeftOf,
    RightOf,
    Over,
}

#[derive(Clone, Debug)]
enum SeqItem {
    Message {
        from: usize,
        to: usize,
        kind: SeqArrowKind,
        label: String,
    },
    Note {
        side: NoteSide,
        p1: usize,
        p2: usize,
        lines: Vec<String>,
    },
    BlockStart {
        kind: String,
        label: String,
    },
    BlockDivider {
        kind: String,
        label: String,
    },
    BlockEnd,
}

#[derive(Default)]
struct SeqDiagram {
    title: Option<String>,
    autonumber: bool,
    participants: Vec<Participant>,
    index: HashMap<String, usize>,
    items: Vec<SeqItem>,
    warnings: Vec<String>,
}

impl SeqDiagram {
    fn ensure_participant(&mut self, id: &str, label: Option<String>, is_actor: bool) -> usize {
        if let Some(&idx) = self.index.get(id) {
            if let Some(lbl) = label {
                self.participants[idx].label = normalize_label(&lbl);
            }
            if is_actor {
                self.participants[idx].is_actor = true;
            }
            return idx;
        }
        let idx = self.participants.len();
        let lbl = label.map(|l| normalize_label(&l)).unwrap_or_else(|| vec![id.to_string()]);
        self.participants.push(Participant {
            label: lbl,
            is_actor,
        });
        self.index.insert(id.to_string(), idx);
        idx
    }
}

/// Render a `sequenceDiagram` Mermaid source.
pub fn render(source: &str, config: &MermaidConfig) -> Result<MermaidArt, MermaidError> {
    let diagram = parse_sequence(source)?;
    if diagram.participants.is_empty() {
        return Err(MermaidError::EmptyDiagram);
    }
    Ok(draw_sequence(&diagram, config))
}

fn parse_sequence(source: &str) -> Result<SeqDiagram, MermaidError> {
    let mut diagram = SeqDiagram::default();
    let mut lines = source
        .lines()
        .map(|l| l.split("%%").next().unwrap_or("").trim())
        .filter(|l| !l.is_empty());

    let Some(header) = lines.next() else {
        return Err(MermaidError::EmptyDiagram);
    };
    if !header.eq_ignore_ascii_case("sequencediagram") {
        return Err(MermaidError::InvalidHeader(header.to_string()));
    }

    let mut msg_num = 0usize;
    let mut block_depth = 0usize;

    for line in lines {
        let lower = line.to_ascii_lowercase();
        if lower == "autonumber" {
            diagram.autonumber = true;
            continue;
        }
        if let Some(rest) = strip_prefix_ci(line, "title ")
            .or_else(|| strip_prefix_ci(line, "title:"))
        {
            diagram.title = Some(rest.trim().to_string());
            continue;
        }
        if let Some(rest) = strip_prefix_ci(line, "participant ") {
            let (id, label) = parse_participant_decl(rest);
            diagram.ensure_participant(&id, label, false);
            continue;
        }
        if let Some(rest) = strip_prefix_ci(line, "actor ") {
            let (id, label) = parse_participant_decl(rest);
            diagram.ensure_participant(&id, label, true);
            continue;
        }
        if strip_prefix_ci(line, "activate ").is_some()
            || strip_prefix_ci(line, "deactivate ").is_some()
            || strip_prefix_ci(line, "create ").is_some()
            || strip_prefix_ci(line, "destroy ").is_some()
            || strip_prefix_ci(line, "box ").is_some()
        {
            continue;
        }
        if lower == "end" {
            if block_depth > 0 {
                block_depth -= 1;
                diagram.items.push(SeqItem::BlockEnd);
            }
            continue;
        }
        if let Some((kind, label)) = parse_block_start(line) {
            block_depth += 1;
            diagram.items.push(SeqItem::BlockStart { kind, label });
            continue;
        }
        if let Some((kind, label)) = parse_block_divider(line) {
            diagram.items.push(SeqItem::BlockDivider { kind, label });
            continue;
        }
        if let Some(rest) = strip_prefix_ci(line, "note ") {
            if let Some(item) = parse_note(&mut diagram, rest) {
                diagram.items.push(item);
            } else {
                diagram.warnings.push(format!("invalid note `{line}`"));
            }
            continue;
        }
        if let Some(mut msg) = parse_message(&mut diagram, line) {
            if diagram.autonumber {
                msg_num += 1;
                if let SeqItem::Message { label, .. } = &mut msg {
                    *label = if label.is_empty() {
                        format!("{msg_num}.")
                    } else {
                        format!("{msg_num}. {label}")
                    };
                }
            }
            diagram.items.push(msg);
            continue;
        }
        diagram.warnings.push(format!("unrecognized sequence line `{line}`"));
    }

    if block_depth > 0 {
        diagram.warnings.push("unclosed sequence control block".to_string());
    }
    Ok(diagram)
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() < prefix.len() {
        return None;
    }
    let (head, tail) = s.split_at(prefix.len());
    head.eq_ignore_ascii_case(prefix).then_some(tail)
}

fn parse_participant_decl(rest: &str) -> (String, Option<String>) {
    if let Some(as_pos) = rest.to_ascii_lowercase().find(" as ") {
        let id = rest[..as_pos].trim().to_string();
        let label = rest[as_pos + 4..].trim().to_string();
        (id, Some(label))
    } else {
        let id = rest.trim().to_string();
        (id, None)
    }
}

fn parse_block_start(line: &str) -> Option<(String, String)> {
    for kw in ["loop", "alt", "opt", "par", "critical", "break", "rect"] {
        if let Some(rest) = strip_prefix_ci(line, kw)
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            return Some((kw.to_string(), rest.trim().to_string()));
        }
    }
    None
}

fn parse_block_divider(line: &str) -> Option<(String, String)> {
    for kw in ["else", "and", "option"] {
        if let Some(rest) = strip_prefix_ci(line, kw)
            && (rest.is_empty() || rest.starts_with(char::is_whitespace))
        {
            return Some((kw.to_string(), rest.trim().to_string()));
        }
    }
    None
}

fn parse_note(diagram: &mut SeqDiagram, rest: &str) -> Option<SeqItem> {
    let colon = rest.find(':')?;
    let target = rest[..colon].trim();
    let text = normalize_label(&rest[colon + 1..]);

    if let Some(who) = strip_prefix_ci(target, "left of ") {
        let p = diagram.ensure_participant(who.trim(), None, false);
        return Some(SeqItem::Note {
            side: NoteSide::LeftOf,
            p1: p,
            p2: p,
            lines: text,
        });
    }
    if let Some(who) = strip_prefix_ci(target, "right of ") {
        let p = diagram.ensure_participant(who.trim(), None, false);
        return Some(SeqItem::Note {
            side: NoteSide::RightOf,
            p1: p,
            p2: p,
            lines: text,
        });
    }
    if let Some(who) = strip_prefix_ci(target, "over ") {
        let parts: Vec<&str> = who.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
        let p1 = diagram.ensure_participant(parts.first()?, None, false);
        let p2 = parts
            .get(1)
            .map_or(p1, |second| diagram.ensure_participant(second, None, false));
        return Some(SeqItem::Note {
            side: NoteSide::Over,
            p1: p1.min(p2),
            p2: p1.max(p2),
            lines: text,
        });
    }
    None
}

fn parse_message(diagram: &mut SeqDiagram, line: &str) -> Option<SeqItem> {
    let (lhs_rhs, raw_label) = match line.find(':') {
        Some(c) => (&line[..c], normalize_label(&line[c + 1..]).join(" ")),
        None => (line, String::new()),
    };

    let arrows: &[(&str, SeqArrowKind)] = &[
        ("<<-->>", SeqArrowKind::BiDashed),
        ("<<->>", SeqArrowKind::BiSolid),
        ("-->>", SeqArrowKind::DashedArrow),
        ("->>", SeqArrowKind::SolidArrow),
        ("--x", SeqArrowKind::DashedCross),
        ("-x", SeqArrowKind::SolidCross),
        ("--)", SeqArrowKind::DashedOpen),
        ("-)", SeqArrowKind::SolidOpen),
        ("-->", SeqArrowKind::DashedOpen),
        ("->", SeqArrowKind::SolidOpen),
    ];

    for &(tok, kind) in arrows {
        if let Some(idx) = lhs_rhs.find(tok) {
            let from_id = lhs_rhs[..idx].trim();
            let to_raw = lhs_rhs[idx + tok.len()..].trim();
            let to_id = to_raw
                .strip_prefix('+')
                .or_else(|| to_raw.strip_prefix('-'))
                .unwrap_or(to_raw)
                .trim();
            if from_id.is_empty() || to_id.is_empty() {
                return None;
            }
            let from = diagram.ensure_participant(from_id, None, false);
            let to = diagram.ensure_participant(to_id, None, false);
            return Some(SeqItem::Message {
                from,
                to,
                kind,
                label: raw_label,
            });
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Timeline Layout & Drawing
// ---------------------------------------------------------------------------

fn draw_sequence(diagram: &SeqDiagram, config: &MermaidConfig) -> MermaidArt {
    let n = diagram.participants.len();
    let box_widths: Vec<usize> = diagram
        .participants
        .iter()
        .map(|p| {
            let max_l = p.label.iter().map(|s| display_width(s)).max().unwrap_or(1);
            let extra = if p.is_actor { 6 } else { 4 };
            (max_l + extra).max(7)
        })
        .collect();
    let header_h = diagram
        .participants
        .iter()
        .map(|p| p.label.len().max(1) + 2)
        .max()
        .unwrap_or(3);

    // Minimum gap between adjacent participant centers.
    let mut adj_gap: Vec<usize> = (0..n.saturating_sub(1))
        .map(|i| (box_widths[i] / 2) + (box_widths[i + 1] / 2) + config.padding_x.max(4))
        .collect();

    // Expand column spacing to fit all message labels and notes cleanly.
    let mut left_margin = 2usize;
    let mut right_extra = 2usize;
    for item in &diagram.items {
        match item {
            SeqItem::Message { from, to, label, .. } => {
                let lw = display_width(label);
                if from == to {
                    let needed = lw + 8;
                    if *from + 1 < n {
                        adj_gap[*from] = adj_gap[*from].max(needed);
                    } else {
                        right_extra = right_extra.max(needed);
                    }
                } else {
                    let lo = (*from).min(*to);
                    let hi = (*from).max(*to);
                    let span_w: usize = adj_gap[lo..hi].iter().sum();
                    let needed = lw + 6;
                    if needed > span_w {
                        let extra = needed - span_w;
                        let count = hi - lo;
                        let per = extra.div_ceil(count);
                        for gap in &mut adj_gap[lo..hi] {
                            *gap += per;
                        }
                    }
                }
            }
            SeqItem::Note { side, p1, p2, lines } => {
                let nw = lines.iter().map(|l| display_width(l)).max().unwrap_or(1) + 4;
                match side {
                    NoteSide::LeftOf => {
                        if *p1 == 0 {
                            left_margin = left_margin.max(nw + 3);
                        } else {
                            adj_gap[*p1 - 1] = adj_gap[*p1 - 1].max(nw + 4);
                        }
                    }
                    NoteSide::RightOf => {
                        if *p1 + 1 < n {
                            adj_gap[*p1] = adj_gap[*p1].max(nw + 4);
                        } else {
                            right_extra = right_extra.max(nw + 4);
                        }
                    }
                    NoteSide::Over => {
                        if p1 == p2 {
                            if *p1 == 0 {
                                left_margin = left_margin.max(nw / 2 + 2);
                            }
                            if *p1 + 1 < n {
                                adj_gap[*p1] = adj_gap[*p1].max(nw + 2);
                            } else {
                                right_extra = right_extra.max(nw / 2 + 3);
                            }
                        } else {
                            let span_w: usize = adj_gap[*p1..*p2].iter().sum();
                            if nw > span_w {
                                let extra = nw - span_w;
                                let per = extra.div_ceil(*p2 - *p1);
                                for gap in &mut adj_gap[*p1..*p2] {
                                    *gap += per;
                                }
                            }
                        }
                    }
                }
            }
            SeqItem::BlockStart { kind, label } | SeqItem::BlockDivider { kind, label } => {
                let header_w = display_width(kind) + display_width(label) + 10;
                let total_span: usize = adj_gap.iter().sum::<usize>() + box_widths[0] / 2 + box_widths[n - 1] / 2;
                if header_w > total_span {
                    right_extra = right_extra.max(header_w - total_span + 4);
                }
            }
            SeqItem::BlockEnd => {}
        }
    }

    // Check max block nesting for left/right block frame padding.
    let mut max_depth = 0usize;
    let mut cur_depth = 0usize;
    for item in &diagram.items {
        match item {
            SeqItem::BlockStart { .. } => {
                cur_depth += 1;
                max_depth = max_depth.max(cur_depth);
            }
            SeqItem::BlockEnd => {
                cur_depth = cur_depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    left_margin = left_margin.max(max_depth * 2 + box_widths[0] / 2 + 1);
    let mut centers = Vec::with_capacity(n);
    let mut cx = left_margin;
    centers.push(cx);
    for gap in &adj_gap {
        cx += *gap;
        centers.push(cx);
    }

    let total_w = centers[n - 1] + box_widths[n - 1] / 2 + right_extra + max_depth * 2 + 2;
    let mut y = 0usize;
    let mut canvas = DiagramCanvas::new(total_w, 16, config.use_ascii);

    // Optional diagram title.
    if let Some(title) = &diagram.title {
        canvas.draw_text_centered(0, y, total_w, title, CellRole::Title);
        y += 2;
    }

    // Top participant boxes.
    let top_y = y;
    for (i, p) in diagram.participants.iter().enumerate() {
        let bw = box_widths[i];
        let bx = centers[i].saturating_sub(bw / 2);
        let shape = if p.is_actor { NodeShape::Rounded } else { NodeShape::Rect };
        canvas.draw_node(bx, top_y, bw, header_h, shape, &p.label);
    }
    let lifeline_start_y = top_y + header_h;
    y = lifeline_start_y + 1;

    // Pre-compute row layout for items & record block frames to draw after lifelines.
    struct BlockFrame {
        top_y: usize,
        bottom_y: usize,
        depth: usize,
        title: String,
        dividers: Vec<(usize, String)>,
    }

    let mut active_blocks: Vec<BlockFrame> = Vec::new();
    let mut finished_blocks: Vec<BlockFrame> = Vec::new();
    let mut item_y: Vec<usize> = Vec::with_capacity(diagram.items.len());

    for item in &diagram.items {
        item_y.push(y);
        match item {
            SeqItem::Message { from, to, .. } => {
                if from == to {
                    y += 4;
                } else {
                    y += 3;
                }
            }
            SeqItem::Note { lines, .. } => {
                y += lines.len().max(1) + 3;
            }
            SeqItem::BlockStart { kind, label } => {
                let depth = active_blocks.len();
                let title = if label.is_empty() {
                    kind.clone()
                } else {
                    format!("{kind}: {label}")
                };
                active_blocks.push(BlockFrame {
                    top_y: y,
                    bottom_y: y + 2,
                    depth,
                    title,
                    dividers: Vec::new(),
                });
                y += 2;
            }
            SeqItem::BlockDivider { kind, label } => {
                if let Some(top) = active_blocks.last_mut() {
                    let text = if label.is_empty() {
                        format!("[{kind}]")
                    } else {
                        format!("[{kind}: {label}]")
                    };
                    top.dividers.push((y, text));
                }
                y += 2;
            }
            SeqItem::BlockEnd => {
                if let Some(mut frame) = active_blocks.pop() {
                    frame.bottom_y = y;
                    finished_blocks.push(frame);
                }
                y += 2;
            }
        }
    }
    // Close any unclosed blocks gracefully.
    while let Some(mut frame) = active_blocks.pop() {
        frame.bottom_y = y;
        finished_blocks.push(frame);
        y += 1;
    }

    let bottom_box_y = y + 1;
    canvas.ensure_size(total_w, bottom_box_y + header_h + 1);

    // Draw vertical lifelines behind messages/notes.
    for &c in &centers {
        canvas.draw_vline(c, lifeline_start_y, bottom_box_y.saturating_sub(1), LineStyle::Dashed, CellRole::Border);
    }

    // Draw control block frames.
    let outer_left = centers[0].saturating_sub(box_widths[0] / 2).saturating_sub(max_depth * 2);
    let outer_right = centers[n - 1] + box_widths[n - 1] / 2 + max_depth * 2;
    for frame in &finished_blocks {
        let fx = outer_left + frame.depth * 2;
        let fr = outer_right.saturating_sub(frame.depth * 2).max(fx + 6);
        let fw = fr - fx + 1;
        let fh = frame.bottom_y.saturating_sub(frame.top_y) + 1;
        canvas.draw_frame(
            fx,
            frame.top_y,
            fw,
            fh,
            false,
            LineStyle::Solid,
            CellRole::SubgraphBorder,
            Some(&frame.title),
        );
        for (div_y, div_label) in &frame.dividers {
            canvas.draw_hline(fx, fr, *div_y, LineStyle::Dashed, CellRole::SubgraphBorder);
            canvas.draw_text(fx + 2, *div_y, div_label, CellRole::Title);
        }
    }

    // Draw messages and notes on top of lifelines.
    for (idx, item) in diagram.items.iter().enumerate() {
        let iy = item_y[idx];
        match item {
            SeqItem::Message { from, to, kind, label } => {
                let style = match kind {
                    SeqArrowKind::DashedArrow
                    | SeqArrowKind::DashedOpen
                    | SeqArrowKind::DashedCross
                    | SeqArrowKind::BiDashed => LineStyle::Dashed,
                    _ => LineStyle::Solid,
                };
                if from == to {
                    let x0 = centers[*from];
                    let loop_x = x0 + 5;
                    canvas.draw_text(x0 + 2, iy, label, CellRole::EdgeLabel);
                    canvas.draw_polyline(
                        &[(x0, iy + 1), (loop_x, iy + 1), (loop_x, iy + 3), (x0 + 1, iy + 3)],
                        style,
                        CellRole::Edge,
                        None,
                        Some(ArrowHead::Left),
                    );
                } else {
                    let x1 = centers[*from];
                    let x2 = centers[*to];
                    let (lo, hi) = (x1.min(x2), x1.max(x2));
                    if !label.is_empty() {
                        canvas.draw_text_centered(lo + 1, iy, hi.saturating_sub(lo + 1), label, CellRole::EdgeLabel);
                    }
                    let going_right = x2 > x1;
                    let sx = if going_right { x1 + 1 } else { x1.saturating_sub(1) };
                    let ex = if going_right { x2.saturating_sub(1) } else { x2 + 1 };
                    let target_head = match kind {
                        SeqArrowKind::SolidCross | SeqArrowKind::DashedCross => Some(ArrowHead::Cross),
                        SeqArrowKind::SolidOpen | SeqArrowKind::DashedOpen => Some(if going_right {
                            ArrowHead::OpenRight
                        } else {
                            ArrowHead::OpenLeft
                        }),
                        _ => Some(if going_right { ArrowHead::Right } else { ArrowHead::Left }),
                    };
                    let start_head = match kind {
                        SeqArrowKind::BiSolid | SeqArrowKind::BiDashed => Some(if going_right {
                            ArrowHead::Left
                        } else {
                            ArrowHead::Right
                        }),
                        _ => None,
                    };
                    canvas.draw_polyline(&[(sx, iy + 1), (ex, iy + 1)], style, CellRole::Edge, start_head, target_head);
                }
            }
            SeqItem::Note { side, p1, p2, lines } => {
                let nw = lines.iter().map(|l| display_width(l)).max().unwrap_or(1) + 4;
                let nh = lines.len().max(1) + 2;
                let nx = match side {
                    NoteSide::LeftOf => centers[*p1].saturating_sub(nw + 2),
                    NoteSide::RightOf => centers[*p1] + 2,
                    NoteSide::Over => {
                        let mid = (centers[*p1] + centers[*p2]) / 2;
                        mid.saturating_sub(nw / 2)
                    }
                };
                canvas.draw_node(nx, iy, nw, nh, NodeShape::Rounded, lines);
            }
            SeqItem::BlockStart { .. } | SeqItem::BlockDivider { .. } | SeqItem::BlockEnd => {}
        }
    }

    // Bottom participant boxes.
    for (i, p) in diagram.participants.iter().enumerate() {
        let bw = box_widths[i];
        let bx = centers[i].saturating_sub(bw / 2);
        let shape = if p.is_actor { NodeShape::Rounded } else { NodeShape::Rect };
        canvas.draw_node(bx, bottom_box_y, bw, header_h, shape, &p.label);
    }

    canvas.to_art(DiagramKind::Sequence, diagram.warnings.clone())
}
