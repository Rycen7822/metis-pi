//! Clean-room parsers and box-drawing renderers for Mermaid `classDiagram` and `erDiagram`.

use std::collections::HashMap;

use metis_tui_render::display_width;

use super::canvas::{ArrowHead, CellRole, DiagramCanvas, FrameStyle, LineStyle, MermaidArt, normalize_label};
use super::graph_layout::{PlacedBox, assign_layers, outer_right_route, vertical_adjacent_route};
use super::{DiagramKind, MermaidConfig, MermaidError, strip_prefix_ci};

// ---------------------------------------------------------------------------
// Shared Compartmented Box Graph (used by Class & ER diagrams)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
struct BoxEntity {
    header_lines: Vec<String>,
    sections: Vec<Vec<String>>,
}

#[derive(Clone, Debug)]
struct BoxRelation {
    from: usize,
    to: usize,
    style: LineStyle,
    left_marker: Option<String>,
    right_marker: Option<String>,
    start_arrow: Option<ArrowHead>,
    end_arrow: Option<ArrowHead>,
    label: Option<String>,
}

fn measure_box(e: &BoxEntity) -> (usize, usize) {
    let mut max_w = e.header_lines.iter().map(|s| display_width(s)).max().unwrap_or(1);
    let mut rows = e.header_lines.len().max(1);
    for sec in &e.sections {
        if !sec.is_empty() {
            rows += 1 + sec.len(); // divider + rows
            for line in sec {
                max_w = max_w.max(display_width(line));
            }
        }
    }
    ((max_w + 4).max(7), rows + 2)
}

fn draw_box_entity(canvas: &mut DiagramCanvas, b: PlacedBox, e: &BoxEntity) {
    canvas.draw_frame(b.x, b.y, b.w, b.h, FrameStyle::border(false), None);
    let mut y = b.y + 1;
    for (idx, hline) in e.header_lines.iter().enumerate() {
        let role = if idx + 1 == e.header_lines.len() {
            CellRole::Title
        } else {
            CellRole::EdgeLabel
        };
        canvas.draw_text_centered(b.x + 1, y, b.w - 2, hline, role);
        y += 1;
    }
    for sec in &e.sections {
        if sec.is_empty() {
            continue;
        }
        canvas.draw_hline(b.x, b.right(), y, LineStyle::Solid, CellRole::Border);
        y += 1;
        for line in sec {
            canvas.draw_text(b.x + 2, y, line, CellRole::Text);
            y += 1;
        }
    }
}

fn layout_and_render_boxes(
    entities: &[BoxEntity],
    relations: &[BoxRelation],
    kind: DiagramKind,
    warnings: Vec<String>,
    config: &MermaidConfig,
) -> MermaidArt {
    let n = entities.len();
    let edge_pairs: Vec<(usize, usize)> = relations.iter().map(|r| (r.from, r.to)).collect();
    let rank = assign_layers(n, &edge_pairs);

    let max_rank = rank.iter().copied().max().unwrap_or(0);
    let mut layers: Vec<Vec<usize>> = vec![Vec::new(); max_rank + 1];
    for (i, &r) in rank.iter().enumerate() {
        layers[r].push(i);
    }

    let dims: Vec<(usize, usize)> = entities.iter().map(measure_box).collect();
    let gap_x = config.padding_x.max(4);
    let gap_y = config.padding_y.max(4);
    let layer_widths: Vec<usize> = layers
        .iter()
        .map(|l| l.iter().map(|&i| dims[i].0).sum::<usize>() + l.len().saturating_sub(1) * gap_x)
        .collect();
    let total_w = layer_widths.iter().copied().max().unwrap_or(10);

    let mut placed = vec![PlacedBox::default(); n];
    let mut cur_y = 0usize;
    for (li, layer) in layers.iter().enumerate() {
        let lh = layer.iter().map(|&i| dims[i].1).max().unwrap_or(3);
        let mut cur_x = (total_w.saturating_sub(layer_widths[li])) / 2;
        for &i in layer {
            let (w, h) = dims[i];
            placed[i] = PlacedBox {
                x: cur_x,
                y: cur_y + (lh - h) / 2,
                w,
                h,
            };
            cur_x += w + gap_x;
        }
        cur_y += lh + gap_y;
    }

    let max_x = placed.iter().map(|b| b.x + b.w).max().unwrap_or(1);
    let max_y = placed.iter().map(|b| b.y + b.h).max().unwrap_or(1);
    let mut canvas = DiagramCanvas::new(max_x + 4, max_y + 4, config.use_ascii);

    for (i, e) in entities.iter().enumerate() {
        draw_box_entity(&mut canvas, placed[i], e);
    }

    let mut outer_right = max_x + 3;
    let mut labels = Vec::new();
    for (idx, rel) in relations.iter().enumerate() {
        let a = placed[rel.from];
        let b = placed[rel.to];
        let la = rank[rel.from];
        let lb = rank[rel.to];
        let (pts, label_pos, left_pos, right_pos) = if rel.from == rel.to {
            let sx = a.right() + 1;
            let sy = a.cy();
            let lx = sx + 3;
            let ly = a.bottom() + 1;
            (
                vec![(sx, sy), (lx, sy), (lx, ly), (a.cx(), ly)],
                (lx + 1, (sy + ly) / 2),
                (sx, sy),
                (a.cx(), ly),
            )
        } else if lb == la + 1 || la == lb + 1 {
            let geom = vertical_adjacent_route(a, b, lb == la + 1);
            (
                geom.points,
                geom.label_pos,
                (geom.start.0 + 1, geom.start.1),
                (geom.end.0 + 1, geom.end.1),
            )
        } else {
            let lane_x = outer_right + (idx % 3) * 2;
            outer_right = outer_right.max(lane_x + 2);
            let geom = outer_right_route(a, b, lane_x);
            (
                geom.points,
                geom.label_pos,
                (geom.start.0, geom.start.1.saturating_sub(1)),
                (geom.end.0, geom.end.1.saturating_sub(1)),
            )
        };
        canvas.draw_polyline(&pts, rel.style, CellRole::Edge, rel.start_arrow, rel.end_arrow);
        if let Some(lm) = &rel.left_marker {
            canvas.draw_text(left_pos.0, left_pos.1, lm, CellRole::EdgeLabel);
        }
        if let Some(rm) = &rel.right_marker {
            canvas.draw_text(right_pos.0, right_pos.1, rm, CellRole::EdgeLabel);
        }
        if let Some(lbl) = &rel.label {
            labels.push((label_pos.0, label_pos.1, lbl.clone()));
        }
    }
    for (lx, ly, lbl) in labels {
        canvas.draw_edge_label(lx, ly, &lbl);
    }
    canvas.to_art(kind, warnings)
}

// ---------------------------------------------------------------------------
// Class Diagram Parser
// ---------------------------------------------------------------------------

struct ClassDef {
    name: String,
    stereotype: Option<String>,
    fields: Vec<String>,
    methods: Vec<String>,
}

fn ensure_class(classes: &mut Vec<ClassDef>, map: &mut HashMap<String, usize>, name: &str) -> usize {
    if let Some(&idx) = map.get(name) {
        return idx;
    }
    let idx = classes.len();
    classes.push(ClassDef {
        name: name.to_string(),
        stereotype: None,
        fields: Vec::new(),
        methods: Vec::new(),
    });
    map.insert(name.to_string(), idx);
    idx
}

/// Render a `classDiagram` Mermaid source.
pub fn render_class(source: &str, config: &MermaidConfig) -> Result<MermaidArt, MermaidError> {
    let mut classes: Vec<ClassDef> = Vec::new();
    let mut map: HashMap<String, usize> = HashMap::new();
    let mut relations: Vec<BoxRelation> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    let mut lines = source
        .lines()
        .map(|l| l.split("%%").next().unwrap_or("").trim())
        .filter(|l| !l.is_empty());

    let Some(header) = lines.next() else {
        return Err(MermaidError::EmptyDiagram);
    };
    if !header.to_ascii_lowercase().starts_with("classdiagram") {
        return Err(MermaidError::InvalidHeader(header.to_string()));
    }

    let mut active_class: Option<usize> = None;
    for line in lines {
        if let Some(cls_idx) = active_class {
            if line == "}" {
                active_class = None;
                continue;
            }
            if line.starts_with("<<") && line.ends_with(">>") {
                classes[cls_idx].stereotype = Some(format!("«{}»", &line[2..line.len() - 2]));
            } else if line.contains('(') {
                classes[cls_idx].methods.push(line.to_string());
            } else {
                classes[cls_idx].fields.push(line.to_string());
            }
            continue;
        }

        if strip_prefix_ci(line, "direction ").is_some()
            || strip_prefix_ci(line, "namespace ").is_some()
            || line == "}"
            || strip_prefix_ci(line, "note ").is_some()
        {
            continue;
        }

        // Annotation: `<<interface>> Foo`
        if line.starts_with("<<")
            && let Some(end_ann) = line.find(">>")
        {
            let stereo = format!("«{}»", &line[2..end_ann]);
            let name = line[end_ann + 2..].trim();
            if !name.is_empty() {
                let idx = ensure_class(&mut classes, &mut map, name);
                classes[idx].stereotype = Some(stereo);
            }
            continue;
        }

        // Class declaration: `class Foo {` or `class Foo`
        if let Some(rest) = strip_prefix_ci(line, "class ") {
            let opens_block = rest.ends_with('{');
            let body = rest.trim_end_matches('{').trim();
            let name = body.split_whitespace().next().unwrap_or("").trim_end_matches('~');
            if !name.is_empty() {
                let idx = ensure_class(&mut classes, &mut map, name);
                if opens_block {
                    active_class = Some(idx);
                }
            }
            continue;
        }

        // Relationship line.
        if let Some(rel) = parse_class_relation(line, &mut classes, &mut map) {
            relations.push(rel);
            continue;
        }

        // Inline member: `ClassName : +int id`
        if let Some(colon) = line.find(':') {
            let lhs = line[..colon].trim();
            let member = line[colon + 1..].trim();
            if !lhs.is_empty() && !lhs.contains(char::is_whitespace) && !member.is_empty() {
                let idx = ensure_class(&mut classes, &mut map, lhs);
                if member.contains('(') {
                    classes[idx].methods.push(member.to_string());
                } else {
                    classes[idx].fields.push(member.to_string());
                }
                continue;
            }
        }

        warnings.push(format!("unrecognized class diagram line `{line}`"));
    }

    if classes.is_empty() {
        return Err(MermaidError::EmptyDiagram);
    }

    let entities: Vec<BoxEntity> = classes
        .into_iter()
        .map(|c| {
            let mut header_lines = Vec::new();
            if let Some(st) = c.stereotype {
                header_lines.push(st);
            }
            header_lines.push(c.name.clone());
            BoxEntity {
                header_lines,
                sections: vec![c.fields, c.methods],
            }
        })
        .collect();

    Ok(layout_and_render_boxes(
        &entities,
        &relations,
        DiagramKind::Class,
        warnings,
        config,
    ))
}

struct ClassRelSpec {
    op: &'static str,
    style: LineStyle,
    start_arrow: Option<ArrowHead>,
    end_arrow: Option<ArrowHead>,
    left_marker: Option<&'static str>,
    right_marker: Option<&'static str>,
}

impl ClassRelSpec {
    const fn new(
        op: &'static str,
        style: LineStyle,
        start_arrow: Option<ArrowHead>,
        end_arrow: Option<ArrowHead>,
        left_marker: Option<&'static str>,
        right_marker: Option<&'static str>,
    ) -> Self {
        Self {
            op,
            style,
            start_arrow,
            end_arrow,
            left_marker,
            right_marker,
        }
    }
}

const CLASS_REL_SPECS: &[ClassRelSpec] = &[
    ClassRelSpec::new("<|--", LineStyle::Solid, Some(ArrowHead::OpenUp), None, None, None),
    ClassRelSpec::new("--|>", LineStyle::Solid, None, Some(ArrowHead::OpenDown), None, None),
    ClassRelSpec::new("<|..", LineStyle::Dashed, Some(ArrowHead::OpenUp), None, None, None),
    ClassRelSpec::new("..|>", LineStyle::Dashed, None, Some(ArrowHead::OpenDown), None, None),
    ClassRelSpec::new("*--", LineStyle::Solid, None, None, Some("◆"), None),
    ClassRelSpec::new("--*", LineStyle::Solid, None, None, None, Some("◆")),
    ClassRelSpec::new("o--", LineStyle::Solid, None, None, Some("◇"), None),
    ClassRelSpec::new("--o", LineStyle::Solid, None, None, None, Some("◇")),
    ClassRelSpec::new("-->", LineStyle::Solid, None, Some(ArrowHead::Down), None, None),
    ClassRelSpec::new("<--", LineStyle::Solid, Some(ArrowHead::Up), None, None, None),
    ClassRelSpec::new("..>", LineStyle::Dashed, None, Some(ArrowHead::Down), None, None),
    ClassRelSpec::new("<..", LineStyle::Dashed, Some(ArrowHead::Up), None, None, None),
    ClassRelSpec::new("--", LineStyle::Solid, None, None, None, None),
    ClassRelSpec::new("..", LineStyle::Dashed, None, None, None, None),
];

fn parse_class_relation(
    line: &str,
    classes: &mut Vec<ClassDef>,
    map: &mut HashMap<String, usize>,
) -> Option<BoxRelation> {
    let (expr, label) = match line.find(':') {
        Some(c) => (&line[..c], Some(normalize_label(&line[c + 1..]).join(" "))),
        None => (line, None),
    };

    for spec in CLASS_REL_SPECS {
        if let Some(pos) = expr.find(spec.op) {
            let lhs = expr[..pos].trim();
            let rhs = expr[pos + spec.op.len()..].trim();
            let (from_name, left_card) = split_class_card(lhs, true);
            let (to_name, right_card) = split_class_card(rhs, false);
            if from_name.is_empty() || to_name.is_empty() {
                continue;
            }
            let from = ensure_class(classes, map, from_name);
            let to = ensure_class(classes, map, to_name);
            return Some(BoxRelation {
                from,
                to,
                style: spec.style,
                left_marker: spec.left_marker.map(str::to_string).or(left_card),
                right_marker: spec.right_marker.map(str::to_string).or(right_card),
                start_arrow: spec.start_arrow,
                end_arrow: spec.end_arrow,
                label: label.filter(|l| !l.is_empty()),
            });
        }
    }
    None
}

fn split_class_card(side: &str, card_on_right: bool) -> (&str, Option<String>) {
    if card_on_right {
        if let Some(q1) = side.find('"')
            && side.ends_with('"')
            && q1 + 1 < side.len()
        {
            return (side[..q1].trim(), Some(side[q1 + 1..side.len() - 1].to_string()));
        }
    } else if let Some(rest) = side.strip_prefix('"')
        && let Some(q2) = rest.find('"')
    {
        return (rest[q2 + 1..].trim(), Some(rest[..q2].to_string()));
    }
    (side.trim(), None)
}

// ---------------------------------------------------------------------------
// ER Diagram Parser
// ---------------------------------------------------------------------------

fn ensure_entity(
    entities: &mut Vec<BoxEntity>,
    map: &mut HashMap<String, usize>,
    name: &str,
) -> usize {
    if let Some(&idx) = map.get(name) {
        return idx;
    }
    let idx = entities.len();
    entities.push(BoxEntity {
        header_lines: vec![name.to_string()],
        sections: vec![Vec::new()],
    });
    map.insert(name.to_string(), idx);
    idx
}

/// Render an `erDiagram` Mermaid source.
pub fn render_er(source: &str, config: &MermaidConfig) -> Result<MermaidArt, MermaidError> {
    let mut entities: Vec<BoxEntity> = Vec::new();
    let mut map: HashMap<String, usize> = HashMap::new();
    let mut relations: Vec<BoxRelation> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    let mut lines = source
        .lines()
        .map(|l| l.split("%%").next().unwrap_or("").trim())
        .filter(|l| !l.is_empty());

    let Some(header) = lines.next() else {
        return Err(MermaidError::EmptyDiagram);
    };
    if !header.to_ascii_lowercase().starts_with("erdiagram") {
        return Err(MermaidError::InvalidHeader(header.to_string()));
    }

    let mut active_ent: Option<usize> = None;
    for line in lines {
        if let Some(ent_idx) = active_ent {
            if line == "}" {
                active_ent = None;
                continue;
            }
            entities[ent_idx].sections[0].push(line.to_string());
            continue;
        }
        if let Some(before) = line.strip_suffix('{') {
            let name = before.trim().trim_matches('"');
            if !name.is_empty() {
                let idx = ensure_entity(&mut entities, &mut map, name);
                active_ent = Some(idx);
            }
            continue;
        }
        if let Some(rel) = parse_er_relation(line, &mut entities, &mut map) {
            relations.push(rel);
            continue;
        }
        // Bare entity declaration (single identifier).
        if !line.contains(char::is_whitespace) && !line.contains(':') {
            ensure_entity(&mut entities, &mut map, line.trim_matches('"'));
            continue;
        }
        warnings.push(format!("unrecognized ER diagram line `{line}`"));
    }

    if entities.is_empty() {
        return Err(MermaidError::EmptyDiagram);
    }

    Ok(layout_and_render_boxes(
        &entities,
        &relations,
        DiagramKind::Er,
        warnings,
        config,
    ))
}

fn parse_er_relation(
    line: &str,
    entities: &mut Vec<BoxEntity>,
    map: &mut HashMap<String, usize>,
) -> Option<BoxRelation> {
    let (expr, label) = match line.find(':') {
        Some(c) => (&line[..c], Some(normalize_label(&line[c + 1..]).join(" "))),
        None => (line, None),
    };
    let tokens: Vec<&str> = expr.split_whitespace().collect();
    if tokens.len() < 3 {
        return None;
    }
    let left_name = tokens[0].trim_matches('"');
    let connector = tokens[1];
    let right_name = tokens[2].trim_matches('"');

    let (style, sep) = if connector.contains("--") {
        (LineStyle::Solid, "--")
    } else if connector.contains("..") {
        (LineStyle::Dashed, "..")
    } else {
        return None;
    };
    let (left_card, right_card) = connector.split_once(sep)?;
    let from = ensure_entity(entities, map, left_name);
    let to = ensure_entity(entities, map, right_name);
    Some(BoxRelation {
        from,
        to,
        style,
        left_marker: (!left_card.is_empty()).then(|| left_card.to_string()),
        right_marker: (!right_card.is_empty()).then(|| right_card.to_string()),
        start_arrow: None,
        end_arrow: None,
        label: label.filter(|l| !l.is_empty()),
    })
}
