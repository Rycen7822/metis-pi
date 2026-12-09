use std::sync::Arc;

use metis_tui_render::{
    CellBuffer, ColorCapability, CopySpanKind, Rect, RowBreakKind, Style, StyledRow, StyledSpan,
    Theme, ThemeToken, clip_styled_spans, display_width, truncate_to_width,
};

use crate::ui::paint_rows_clamped;

use super::cache::{cache_key_tree, cached_rows_or_build};
use super::compact::is_exploration_tool_name;
use super::{
    CODEMODE_NESTED_CAP, CODEMODE_ORANGE, COLLAPSED_PREVIEW_LINES, CardRenderCtx,
    CodemodeTreeCard, EXPANDED_MAX_LINES, ExplorationGroupCard, ExplorationMember, KnownToolKind,
    ToolCardStatus, append_rail_output_rows,
};

impl CodemodeTreeCard {
    pub fn render_rows(
        &self,
        width: usize,
        theme: &Theme,
        global_expanded: bool,
        color_cap: ColorCapability,
    ) -> Vec<StyledRow> {
        self.render_rows_arc(width, theme, global_expanded, color_cap).to_vec()
    }

    pub fn render_rows_arc(
        &self,
        width: usize,
        theme: &Theme,
        global_expanded: bool,
        color_cap: ColorCapability,
    ) -> Arc<[StyledRow]> {
        if width == 0 {
            return Arc::from([]);
        }
        let key = cache_key_tree(self, width, theme, global_expanded, color_cap);
        cached_rows_or_build(key, || {
            let ctx = CardRenderCtx { width, theme, global_expanded, color_cap };
            let mut out = Vec::new();
            self.render_recursive(&ctx, "", "", &mut out, 0);
            out
        })
    }

    fn render_recursive(
        &self,
        ctx: &CardRenderCtx<'_>,
        header_prefix: &str,
        body_prefix: &str,
        out: &mut Vec<StyledRow>,
        depth: usize,
    ) {
        if ctx.width == 0 || depth > 16 {
            return;
        }
        out.extend(self.root.render_rows_prefixed(ctx, header_prefix, body_prefix));
        if self.root.kind() != KnownToolKind::Codemode {
            let count = self.children.len();
            for (idx, child) in self.children.iter().enumerate() {
                let is_last = idx + 1 == count;
                let child_header = format!("{body_prefix}{}", if is_last { "└─ " } else { "├─ " });
                let child_body = format!("{body_prefix}{}", if is_last { "   " } else { "│  " });
                child.render_recursive(ctx, &child_header, &child_body, out, depth + 1);
            }
            return;
        }

        let expanded = self.root.is_expanded(ctx.global_expanded);
        let running = self.root.status.is_running();
        let is_err = self.root.status.is_error();
        let dim = ctx.theme.fg(ThemeToken::Dim);
        let count = self.children.len();

        if count == 0 {
            if !matches!(self.root.status, ToolCardStatus::Pending) {
                let title = if is_err {
                    "Script failed"
                } else if running {
                    "Running script"
                } else {
                    "Ran script"
                };
                let mut spans = Vec::new();
                if !body_prefix.is_empty() {
                    spans.push(StyledSpan::new(body_prefix, dim));
                }
                spans.push(StyledSpan::new("• ", dim));
                spans.push(StyledSpan::new(title, ctx.theme.fg(ThemeToken::ToolTitle).bold()));
                out.push(StyledRow::decoration(
                    clip_styled_spans(&spans, ctx.width),
                    RowBreakKind::HardNewline,
                ));
            }
        } else {
            let start = if !expanded && count > CODEMODE_NESTED_CAP {
                let hidden = count - CODEMODE_NESTED_CAP;
                out.push(StyledRow::decoration(
                    vec![StyledSpan::new(
                        truncate_to_width(
                            &format!("{body_prefix}… {hidden} earlier calls (Ctrl+O to expand)"),
                            ctx.width,
                            "…",
                        ),
                        dim,
                    )],
                    RowBreakKind::HardNewline,
                ));
                count - CODEMODE_NESTED_CAP
            } else {
                0
            };
            let visible = &self.children[start..];
            let mut i = 0;
            while i < visible.len() {
                if is_codemode_exploration_leaf(&visible[i]) {
                    let mut members = Vec::new();
                    while i < visible.len() && is_codemode_exploration_leaf(&visible[i]) {
                        let c = &visible[i].root;
                        members.push(ExplorationMember {
                            tool_call_id: c.tool_call_id.clone(),
                            tool_name: c.tool_name.clone(),
                            args_summary: c.args_summary.clone(),
                            status: c.status.clone(),
                            output_preview: c.output_preview.clone(),
                            image_count: 0,
                        });
                        i += 1;
                    }
                    let inner_w = ctx.width.saturating_sub(display_width(body_prefix)).max(1);
                    let mut group_rows = ExplorationGroupCard { members }
                        .render_rows(inner_w, ctx.theme, expanded, ctx.color_cap);
                    if !body_prefix.is_empty() {
                        for r in &mut group_rows {
                            r.prepend(&[(StyledSpan::new(body_prefix, dim), CopySpanKind::Decoration)]);
                        }
                    }
                    out.extend(group_rows);
                } else {
                    visible[i].render_recursive(ctx, body_prefix, body_prefix, out, depth + 1);
                    i += 1;
                }
            }
            if visible.iter().any(|c| c.root.history_missing_result) {
                out.push(StyledRow::decoration(
                    vec![StyledSpan::new(
                        truncate_to_width(
                            &format!("{body_prefix}Nested results unavailable (history or display cache limit)"),
                            ctx.width,
                            "…",
                        ),
                        dim,
                    )],
                    RowBreakKind::HardNewline,
                ));
            }
        }

        if !running && !self.root.output_preview.trim().is_empty() {
            let stripped = strip_codemode_output_header(&self.root.output_preview);
            if expanded && !stripped.trim().is_empty() {
                out.push(StyledRow::decoration(
                    vec![StyledSpan::new(
                        truncate_to_width(&format!("{body_prefix}Script output"), ctx.width, "…"),
                        dim,
                    )],
                    RowBreakKind::HardNewline,
                ));
                let style = if is_err {
                    ctx.theme.fg(ThemeToken::Error)
                } else {
                    ctx.theme.fg(ThemeToken::ToolOutput).dim()
                };
                append_rail_output_rows(stripped, body_prefix, ctx.width, ctx.theme, style, EXPANDED_MAX_LINES, out);
            } else if !expanded && is_err && !self.children.iter().any(|c| c.root.status.is_error()) {
                let err_snippet = extract_codemode_error_snippet(stripped);
                if !err_snippet.is_empty() {
                    append_rail_output_rows(
                        err_snippet,
                        body_prefix,
                        ctx.width,
                        ctx.theme,
                        ctx.theme.fg(ThemeToken::Error),
                        COLLAPSED_PREVIEW_LINES,
                        out,
                    );
                }
            }
        }

        let effective_ms = self
            .root
            .status
            .duration_ms()
            .or_else(|| parse_codemode_wall_time_ms(&self.root.output_preview));
        if !running || effective_ms.is_some() {
            let orange = Style::new().fg(CODEMODE_ORANGE.downgrade(ctx.color_cap));
            let time_text = match effective_ms {
                Some(ms) if running => format!("Elapsed {}", format_codemode_duration(ms)),
                Some(ms) => format!("Took {}", format_codemode_duration(ms)),
                None => "Took —".to_string(),
            };
            let mut footer_spans = Vec::new();
            if !body_prefix.is_empty() {
                footer_spans.push(StyledSpan::new(body_prefix, dim));
            }
            footer_spans.push(StyledSpan::new(time_text, orange));
            if is_err {
                footer_spans.push(StyledSpan::new(" [error]", ctx.theme.fg(ThemeToken::Error)));
            }
            out.push(StyledRow::decoration(
                clip_styled_spans(&footer_spans, ctx.width),
                RowBreakKind::HardNewline,
            ));
        }
    }

    pub fn render(
        &self,
        buf: &mut CellBuffer,
        area: Rect,
        theme: &Theme,
        global_expanded: bool,
        color_cap: ColorCapability,
    ) -> u16 {
        if area.is_empty() {
            return 0;
        }
        let rows = self.render_rows_arc(usize::from(area.width), theme, global_expanded, color_cap);
        paint_rows_clamped(buf, area, &rows)
    }
}

fn format_codemode_duration(ms: u64) -> String {
    let seconds = ms as f64 / 1000.0;
    if seconds < 60.0 {
        return format!("{seconds:.1}s");
    }
    let total_seconds = ms / 1000;
    let minutes = total_seconds / 60;
    let remainder = total_seconds % 60;
    if minutes < 60 {
        return format!("{minutes}m {remainder}s");
    }
    format!("{}h {}m {}s", minutes / 60, minutes % 60, remainder)
}

fn is_codemode_exploration_leaf(node: &CodemodeTreeCard) -> bool {
    node.children.is_empty()
        && is_exploration_tool_name(&node.root.tool_name, node.root.args_summary.as_deref())
}

pub fn parse_codemode_wall_time_ms(text: &str) -> Option<u64> {
    for line in text.lines().take(4) {
        if let Some(rest) = line.trim().strip_prefix("Wall time ")
            && let Some(num) = rest.strip_suffix(" seconds")
            && let Ok(secs) = num.trim().parse::<f64>()
            && secs.is_finite()
            && secs >= 0.0
        {
            return Some((secs * 1000.0).round() as u64);
        }
    }
    None
}

fn strip_codemode_output_header(text: &str) -> &str {
    let mut lines = text.split_inclusive('\n');
    let Some(l1) = lines.next() else {
        return text;
    };
    let t1 = l1.trim_end_matches(['\r', '\n']);
    if t1 != "Script completed" && t1 != "Script failed" {
        return text;
    }
    let Some(l2) = lines.next() else {
        return "";
    };
    let t2 = l2.trim_end_matches(['\r', '\n']);
    if !t2.starts_with("Wall time ") || !t2.ends_with(" seconds") {
        return text;
    }
    let Some(l3) = lines.next() else {
        return "";
    };
    let t3 = l3.trim_end_matches(['\r', '\n']);
    if t3 == "Output:" {
        &text[l1.len() + l2.len() + l3.len()..]
    } else {
        &text[l1.len() + l2.len()..]
    }
}

fn extract_codemode_error_snippet(stripped: &str) -> &str {
    if let Some(pos) = stripped.find("Script error:") {
        return stripped[pos..].trim();
    }
    stripped.trim()
}
