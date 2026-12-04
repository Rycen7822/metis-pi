use std::sync::Arc;

use metis_tui_render::{
    ColorCapability, CopySpan, CopySpanKind, MarkdownOptions, RowBreakKind, StreamingMarkdown,
    StyledRow, StyledSpan, Theme, ThemeToken, WrapInputSpan, WrapOptions, render_markdown,
    wrap_spans,
};
use metis_tui_visual::{
    CellDimensions, VisualMarkdownHooks, calculate_image_cell_size, image_fallback_row,
};
use metis_tui_widgets::{
    CodemodeTreeCard, CompactToolCard, ThinkingBlockCard, ThinkingDisplayMode,
};

use super::{ContentBlock, DocEntry, EntryKind, RenderedImagePlacement, ToolCardData};

pub(super) struct EntryRenderCtx<'a> {
    pub width: usize,
    pub theme: &'a Theme,
    pub tools_expanded: bool,
    pub thinking_mode: ThinkingDisplayMode,
    pub kitty_graphics: bool,
    pub cell_dims: CellDimensions,
    pub home_dir: Option<&'a str>,
}

pub(super) fn render_doc_entry(
    entry: &DocEntry,
    ctx: &EntryRenderCtx<'_>,
    streaming_md: &mut StreamingMarkdown,
    streaming_md_key: &mut Option<(String, String)>,
) -> (Vec<StyledRow>, Vec<RenderedImagePlacement>) {
    let width = ctx.width.max(8);
    let theme = ctx.theme;
    let mut rows = Vec::new();
    let mut images = Vec::new();

    let Some(body) = &entry.hydrated else {
        let label = format!("⋯ [{} dehydrated, {} bytes]", entry.id, entry.raw_bytes);
        rows.push(StyledRow::decoration(
            vec![StyledSpan::new(label, theme.fg(ThemeToken::Dim))],
            RowBreakKind::BlockBoundary,
        ));
        return (rows, images);
    };

    match &entry.kind {
        EntryKind::User => {
            let bg = theme.color(ThemeToken::UserMessageBg);
            let fg_style = theme.fg(ThemeToken::UserMessageText).bg(bg);
            let opts = WrapOptions {
                first_prefix: vec![(
                    StyledSpan::new("› ", theme.fg(ThemeToken::Accent).bg(bg).bold()),
                    CopySpanKind::Decoration,
                )],
                continuation_prefix: vec![(
                    StyledSpan::new("  ", fg_style),
                    CopySpanKind::Decoration,
                )],
                final_break: RowBreakKind::BlockBoundary,
                preserve_whitespace: false,
            };
            let text = join_text_blocks(&body.blocks);
            rows.extend(wrap_spans(&[WrapInputSpan::content(text, fg_style)], width, &opts));
        }
        EntryKind::Assistant => {
            let md_opts = MarkdownOptions::default();
            for block in &body.blocks {
                if block.block_kind == "thinking" {
                    let card = ThinkingBlockCard::new(&block.text, None);
                    rows.extend(card.render_rows(width, theme, ctx.thinking_mode));
                } else if !block.text.is_empty() {
                    let hooks = VisualMarkdownHooks::enabled().with_streaming(entry.is_live);
                    if entry.is_live {
                        let key = (entry.id.clone(), block.part_id.clone());
                        if streaming_md_key.as_ref() != Some(&key) {
                            streaming_md.invalidate();
                            *streaming_md_key = Some(key);
                        }
                        rows.extend(streaming_md.render(&block.text, width, theme, &hooks, false));
                    } else {
                        rows.extend(render_markdown(&block.text, width, theme, &md_opts, &hooks));
                    }
                }
            }
            if !body.child_tools.is_empty() {
                rows.extend(render_tool_tree(&body.child_tools, width, theme, ctx.tools_expanded));
            }
        }
        EntryKind::ToolCall | EntryKind::ToolResult => {
            let mut flat = Vec::with_capacity(1 + body.child_tools.len());
            if let Some(card) = &body.tool_card {
                flat.push(card.clone());
            }
            flat.extend(body.child_tools.iter().cloned());
            rows.extend(render_tool_tree(&flat, width, theme, ctx.tools_expanded));
        }
        EntryKind::Bash => {
            if let Some(card) = &body.bash_card {
                let mut view_card = card.clone();
                if ctx.tools_expanded {
                    view_card.expanded = true;
                }
                rows.extend(view_card.render_rows(width, theme));
            }
        }
        EntryKind::Compaction | EntryKind::BranchSummary => {
            let title = if entry.kind == EntryKind::Compaction {
                "── Compaction Summary ──"
            } else {
                "── Branch Summary ──"
            };
            rows.push(StyledRow::decoration(
                vec![StyledSpan::new(title, theme.fg(ThemeToken::CustomMessageLabel).bold())],
                RowBreakKind::HardNewline,
            ));
            let muted = theme.fg(ThemeToken::Muted);
            let opts = WrapOptions {
                first_prefix: vec![(StyledSpan::new("  ", muted), CopySpanKind::Decoration)],
                continuation_prefix: vec![(StyledSpan::new("  ", muted), CopySpanKind::Decoration)],
                final_break: RowBreakKind::BlockBoundary,
                preserve_whitespace: false,
            };
            let text = join_text_blocks(&body.blocks);
            rows.extend(wrap_spans(&[WrapInputSpan::content(text, muted)], width, &opts));
        }
        EntryKind::Custom(label) => {
            let (header_text, header_tok) = if label == "goal-judge-summary" {
                ("▸ Goal Judge Summary (click to inspect)".to_string(), ThemeToken::Accent)
            } else {
                (format!("[{label}]"), ThemeToken::CustomMessageLabel)
            };
            rows.push(StyledRow::decoration(
                vec![StyledSpan::new(header_text, theme.fg(header_tok).bold())],
                RowBreakKind::HardNewline,
            ));
            let text = body
                .fetched_body
                .clone()
                .unwrap_or_else(|| join_text_blocks(&body.blocks));
            if !text.is_empty() {
                rows.extend(wrap_spans(
                    &[WrapInputSpan::content(text, theme.fg(ThemeToken::CustomMessageText))],
                    width,
                    &WrapOptions {
                        final_break: RowBreakKind::BlockBoundary,
                        ..WrapOptions::default()
                    },
                ));
            }
        }
        EntryKind::Notice => {
            let warn = theme.fg(ThemeToken::Warning);
            let opts = WrapOptions {
                first_prefix: vec![(StyledSpan::new("! ", warn.bold()), CopySpanKind::Decoration)],
                continuation_prefix: vec![(StyledSpan::new("  ", warn), CopySpanKind::Decoration)],
                final_break: RowBreakKind::BlockBoundary,
                preserve_whitespace: false,
            };
            let text = join_text_blocks(&body.blocks);
            rows.extend(wrap_spans(&[WrapInputSpan::content(text, warn)], width, &opts));
        }
    }

    if let Some(extra) = &body.fetched_body
        && !extra.is_empty()
        && !matches!(entry.kind, EntryKind::Custom(_))
    {
        rows.extend(wrap_spans(
            &[WrapInputSpan::content(extra.clone(), theme.fg(ThemeToken::ToolOutput))],
            width,
            &WrapOptions {
                final_break: RowBreakKind::BlockBoundary,
                preserve_whitespace: true,
                ..WrapOptions::default()
            },
        ));
    }

    for img in &body.images {
        if ctx.kitty_graphics
            && let (Some(png), Some(dims)) = (&img.png_bytes, img.dims)
        {
            let cell_size = calculate_image_cell_size(
                dims,
                width.min(u16::MAX as usize) as u16,
                Some(24),
                ctx.cell_dims,
                true,
            );
            let local_start_row = rows.len();
            images.push(RenderedImagePlacement {
                image_id: img.image_id,
                generation: img.generation,
                local_start_row,
                cell_size,
                dims,
                png_bytes: Arc::clone(png),
            });
            for _ in 0..usize::from(cell_size.rows.max(1)) {
                rows.push(StyledRow::decoration(Vec::new(), RowBreakKind::HardNewline));
            }
        } else {
            rows.push(image_fallback_row(
                &img.mime_type,
                img.dims,
                img.path.as_deref(),
                true,
                ctx.home_dir,
                theme,
            ));
        }
    }

    rows.push(StyledRow::decoration(Vec::new(), RowBreakKind::BlockBoundary));
    (rows, images)
}

fn render_tool_tree(
    cards: &[ToolCardData],
    width: usize,
    theme: &Theme,
    expanded: bool,
) -> Vec<StyledRow> {
    if cards.is_empty() {
        return Vec::new();
    }
    let compact: Vec<CompactToolCard> = cards.iter().map(ToolCardData::to_render_card).collect();
    let trees = CodemodeTreeCard::from_flat_calls(compact);
    let mut rows = Vec::new();
    for tree in trees {
        rows.extend(tree.render_rows(width, theme, expanded, ColorCapability::TrueColor));
    }
    rows
}

pub(super) fn join_text_blocks(blocks: &[ContentBlock]) -> String {
    let mut out = String::new();
    for block in blocks {
        if block.block_kind == "thinking" {
            continue;
        }
        if !out.is_empty() && !block.text.is_empty() {
            out.push('\n');
        }
        out.push_str(&block.text);
    }
    out
}

pub(super) fn estimate_rows_bytes(rows: &[StyledRow]) -> usize {
    let mut total = std::mem::size_of_val(rows);
    for row in rows {
        total += row.soft_wrap_bridge.capacity();
        total += row.cells.capacity() * std::mem::size_of::<StyledSpan>();
        for span in &row.cells {
            total += span.text.capacity();
            if let Some(url) = &span.hyperlink {
                total += url.capacity();
            }
        }
        total += row.copy_spans.capacity() * std::mem::size_of::<CopySpan>();
        for cs in &row.copy_spans {
            match &cs.kind {
                CopySpanKind::LogicalRange { text, .. }
                | CopySpanKind::Literal(text)
                | CopySpanKind::Separator(text) => total += text.capacity(),
                CopySpanKind::Decoration => {}
            }
        }
    }
    total
}
