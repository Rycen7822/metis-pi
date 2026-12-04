//! Pure-Rust clean-room Mermaid terminal diagram renderer supporting
//! `flowchart`/`graph` (TD/TB/LR/RL/BT, shapes, labels, edges, subgraphs),
//! `sequenceDiagram`, `stateDiagram`, `classDiagram`, and `erDiagram`,
//! with graceful width-overflow & warning fallback and `MarkdownHooks` integration.

pub mod canvas;
mod class_er;
mod flowchart;
mod graph_layout;
mod sequence;

use std::fmt;

use metis_tui_render::{
    CopySpan, CopySpanKind, MarkdownHooks, RowBreakKind, Style, StyledRow, StyledSpan, Theme,
    ThemeToken, WrapInputSpan, WrapOptions, display_width, wrap_spans,
};

use crate::attach_source_copy_spans;
pub use canvas::{CellRole, FrameStyle, LineStyle, MermaidArt, NodeShape};

/// Supported Mermaid diagram kinds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DiagramKind {
    Flowchart,
    State,
    Sequence,
    Class,
    Er,
}

/// Layout direction for flowcharts and state diagrams.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Direction {
    #[default]
    Td,
    Tb,
    Bt,
    Lr,
    Rl,
}

impl Direction {
    pub fn parse(token: &str) -> Option<Self> {
        match token.trim().to_ascii_uppercase().as_str() {
            "TD" => Some(Self::Td),
            "TB" => Some(Self::Tb),
            "BT" => Some(Self::Bt),
            "LR" => Some(Self::Lr),
            "RL" => Some(Self::Rl),
            _ => None,
        }
    }
}

/// Error returned when a Mermaid diagram source cannot be parsed or is empty.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MermaidError {
    EmptyDiagram,
    InvalidHeader(String),
    UnsupportedDiagram(String),
}

impl fmt::Display for MermaidError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyDiagram => write!(f, "empty Mermaid diagram"),
            Self::InvalidHeader(h) => write!(f, "invalid Mermaid header `{h}`"),
            Self::UnsupportedDiagram(h) => write!(f, "unsupported Mermaid diagram `{h}`"),
        }
    }
}

impl std::error::Error for MermaidError {}

/// Rendering options for Mermaid ASCII/Unicode terminal output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MermaidConfig {
    /// Emit pure ASCII (`+-|>`) instead of Unicode box-drawing glyphs.
    pub use_ascii: bool,
    /// Minimum horizontal gap between nodes/participants.
    pub padding_x: usize,
    /// Minimum vertical gap between layers.
    pub padding_y: usize,
    /// Optional direction override for flowchart / state diagrams.
    pub direction: Option<Direction>,
}

impl Default for MermaidConfig {
    fn default() -> Self {
        Self {
            use_ascii: false,
            padding_x: 4,
            padding_y: 3,
            direction: None,
        }
    }
}

/// Rendering mode matching `pi` `MermaidRenderingMode`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MermaidRenderMode {
    /// Do not render diagrams; keep raw fenced code blocks.
    Off,
    /// Render complete diagrams and show warnings/fallback on width overflow.
    #[default]
    Complete,
    /// Render partial diagrams while streaming (suppressing warnings until final).
    Streaming,
}

/// Copy provenance mode for rendered Mermaid diagrams.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MermaidCopyMode {
    /// Selecting a rendered diagram copies its original Mermaid source (zero box-drawing artifacts).
    #[default]
    MermaidSource,
    /// Selecting copies the plain rendered diagram lines.
    RenderedDiagram,
}

/// Configuration for `MermaidMarkdownHooks`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MermaidHookConfig {
    pub mode: MermaidRenderMode,
    pub copy_mode: MermaidCopyMode,
    pub render: MermaidConfig,
    pub is_streaming: bool,
    pub code_indent: String,
}

impl Default for MermaidHookConfig {
    fn default() -> Self {
        Self {
            mode: MermaidRenderMode::Complete,
            copy_mode: MermaidCopyMode::MermaidSource,
            render: MermaidConfig::default(),
            is_streaming: false,
            code_indent: "  ".to_string(),
        }
    }
}

/// Strip a Mermaid `%%` line comment outside double-quoted strings.
pub(super) fn strip_comment(line: &str) -> &str {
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

/// Case-insensitively strip an ASCII prefix (UTF-8 safe because `head` is validated ASCII).
pub(super) fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.as_bytes().get(..prefix.len())?;
    if !head.eq_ignore_ascii_case(prefix.as_bytes()) {
        return None;
    }
    Some(&s[prefix.len()..])
}

/// Case-insensitively strip a leading ASCII keyword followed by EOF or whitespace.
pub(super) fn strip_ci_word<'a>(s: &'a str, word: &str) -> Option<&'a str> {
    let tail = strip_prefix_ci(s, word)?;
    if tail.is_empty() || tail.starts_with(char::is_whitespace) {
        Some(tail.trim())
    } else {
        None
    }
}

/// Strip optional YAML frontmatter (`---\n...\n---`) and leading `%%` comments to find the header line.
fn strip_frontmatter(source: &str) -> &str {
    let trimmed = source.trim_start();
    if let Some(after_open) = trimmed.strip_prefix("---\n").or_else(|| trimmed.strip_prefix("---\r\n"))
        && let Some(end) = after_open.find("\n---")
    {
        let rest = &after_open[end + 4..];
        return rest.strip_prefix('\r').unwrap_or(rest).strip_prefix('\n').unwrap_or(rest);
    }
    trimmed
}

/// Detect the Mermaid diagram kind from the first non-comment, non-blank header line.
pub fn detect_diagram_kind(source: &str) -> Option<DiagramKind> {
    let body = strip_frontmatter(source);
    let first = body
        .lines()
        .map(|l| l.split("%%").next().unwrap_or("").trim())
        .find(|l| !l.is_empty())?;
    let lower = first.to_ascii_lowercase();
    let word = lower.split_whitespace().next().unwrap_or("");
    match word {
        "flowchart" | "graph" => Some(DiagramKind::Flowchart),
        "statediagram" | "statediagram-v2" => Some(DiagramKind::State),
        "sequencediagram" => Some(DiagramKind::Sequence),
        "classdiagram" => Some(DiagramKind::Class),
        "erdiagram" => Some(DiagramKind::Er),
        _ => None,
    }
}

/// Render a Mermaid diagram source into `MermaidArt`.
pub fn render_mermaid(source: &str, config: &MermaidConfig) -> Result<MermaidArt, MermaidError> {
    let body = strip_frontmatter(source);
    let first = body
        .lines()
        .map(|l| l.split("%%").next().unwrap_or("").trim())
        .find(|l| !l.is_empty())
        .ok_or(MermaidError::EmptyDiagram)?;
    let kind = detect_diagram_kind(body).ok_or_else(|| MermaidError::UnsupportedDiagram(first.to_string()))?;

    match kind {
        DiagramKind::Flowchart | DiagramKind::State => flowchart::render(body, kind, config),
        DiagramKind::Sequence => sequence::render(body, config),
        DiagramKind::Class => class_er::render_class(body, config),
        DiagramKind::Er => class_er::render_er(body, config),
    }
}

/// Standalone `MarkdownHooks` adapter rendering ` ```mermaid ` blocks into themed `StyledRow`s.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MermaidMarkdownHooks {
    pub config: MermaidHookConfig,
}

impl MarkdownHooks for MermaidMarkdownHooks {
    fn render_mermaid_block(&self, source: &str, width: usize, theme: &Theme) -> Option<Vec<StyledRow>> {
        render_mermaid_rows(source, width, theme, &self.config)
    }
}

/// Render a ` ```mermaid ` block into themed `StyledRow`s with width-overflow & warning fallback
/// matching `references/pi/packages/coding-agent/src/modes/interactive/components/mermaid.ts`.
pub fn render_mermaid_rows(
    source: &str,
    avail_width: usize,
    theme: &Theme,
    cfg: &MermaidHookConfig,
) -> Option<Vec<StyledRow>> {
    if cfg.mode == MermaidRenderMode::Off || (cfg.is_streaming && cfg.mode != MermaidRenderMode::Streaming) {
        return None;
    }

    let avail_width = avail_width.max(1);
    let art = match render_mermaid(source, &cfg.render) {
        Ok(a) => a,
        Err(_) => return None,
    };

    // Warnings come first: a diagram with warnings stays unrendered once finalized.
    if !cfg.is_streaming && !art.warnings.is_empty() {
        let suffix = if art.warnings.len() > 1 {
            format!(" (+{} more)", art.warnings.len() - 1)
        } else {
            String::new()
        };
        let warning = format!("Mermaid diagram not rendered: {}{suffix}", art.warnings[0]);
        return Some(render_fallback_with_warning(source, avail_width, theme, &cfg.code_indent, &warning));
    }

    // Width overflow check: show raw source + warning when finalized, or raw source while streaming.
    if art.width > avail_width {
        if cfg.is_streaming {
            return None;
        }
        let warning = format!(
            "Mermaid diagram not rendered: needs {} columns, {avail_width} available",
            art.width
        );
        return Some(render_fallback_with_warning(source, avail_width, theme, &cfg.code_indent, &warning));
    }

    Some(art_to_styled_rows(&art, source, theme, cfg.copy_mode))
}

fn role_style(role: CellRole, theme: &Theme) -> Style {
    match role {
        CellRole::Space => Style::new(),
        CellRole::Border | CellRole::SubgraphBorder => theme.fg(ThemeToken::BorderMuted),
        CellRole::Text | CellRole::EdgeLabel => theme.fg(ThemeToken::Text),
        CellRole::Edge => theme.fg(ThemeToken::Accent),
        CellRole::Title => theme.fg(ThemeToken::Accent).bold(),
    }
}

fn art_to_styled_rows(art: &MermaidArt, source: &str, theme: &Theme, copy_mode: MermaidCopyMode) -> Vec<StyledRow> {
    let trimmed_src = source.trim();
    let total = art.styled.len();
    let mut rows = Vec::with_capacity(total);

    for (idx, spans) in art.styled.iter().enumerate() {
        let brk = if idx + 1 == total {
            RowBreakKind::BlockBoundary
        } else {
            RowBreakKind::HardNewline
        };
        let cells: Vec<StyledSpan> = spans
            .iter()
            .map(|(text, role)| StyledSpan::new(text.clone(), role_style(*role, theme)))
            .collect();
        let row_w: usize = cells.iter().map(StyledSpan::display_width).sum();

        let copy_spans = match copy_mode {
            MermaidCopyMode::MermaidSource => Vec::new(),
            MermaidCopyMode::RenderedDiagram => {
                let plain = art.plain.get(idx).cloned().unwrap_or_default();
                vec![CopySpan {
                    col_start: 0,
                    col_end: row_w,
                    kind: CopySpanKind::Literal(plain),
                }]
            }
        };

        rows.push(StyledRow {
            cells,
            copy_spans,
            line_break: brk,
            soft_wrap_bridge: String::new(),
        });
    }
    if copy_mode == MermaidCopyMode::MermaidSource {
        attach_source_copy_spans(&mut rows, 0, trimmed_src);
    }
    rows
}

fn render_fallback_with_warning(
    source: &str,
    width: usize,
    theme: &Theme,
    code_indent: &str,
    warning: &str,
) -> Vec<StyledRow> {
    let border_style = theme.fg(ThemeToken::MdCodeBlockBorder);
    let code_style = theme.fg(ThemeToken::MdCodeBlock);
    let warn_style = theme.fg(ThemeToken::Warning);
    let mut rows = Vec::new();

    rows.push(StyledRow::decoration(
        vec![StyledSpan::new("```mermaid", border_style)],
        RowBreakKind::HardNewline,
    ));

    let mut prefix = Vec::new();
    if !code_indent.is_empty() && display_width(code_indent) < width {
        prefix.push((StyledSpan::new(code_indent, Style::new()), CopySpanKind::Decoration));
    }
    let wrap_opts = WrapOptions {
        first_prefix: prefix.clone(),
        continuation_prefix: prefix,
        final_break: RowBreakKind::HardNewline,
        preserve_whitespace: true,
    };
    let trimmed = source.strip_suffix('\n').unwrap_or(source);
    rows.extend(wrap_spans(&[WrapInputSpan::content(trimmed, code_style)], width, &wrap_opts));

    rows.push(StyledRow::decoration(
        vec![StyledSpan::new("```", border_style)],
        RowBreakKind::HardNewline,
    ));

    // Warning line is decorative so copying the code block never includes the warning banner.
    let warn_opts = WrapOptions {
        first_prefix: Vec::new(),
        continuation_prefix: Vec::new(),
        final_break: RowBreakKind::BlockBoundary,
        preserve_whitespace: false,
    };
    rows.extend(wrap_spans(&[WrapInputSpan::decoration(warning, warn_style)], width, &warn_opts));
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use metis_tui_render::{MarkdownOptions, SelectionExtractor, SelectionRange, render_markdown};

    #[test]
    fn renders_flowchart_directions_shapes_labels_and_subgraphs() {
        let src = r#"
flowchart TD
    subgraph API [API Layer]
        A[Client] -->|HTTP| B{Auth?}
    end
    B -->|Yes| C([Service])
    B -->|No| D[(Error Log)]
"#;
        let art = render_mermaid(src, &MermaidConfig::default()).unwrap();
        assert_eq!(art.kind, DiagramKind::Flowchart);
        assert!(art.warnings.is_empty(), "unexpected warnings: {:?}", art.warnings);
        let text = art.plain.join("\n");
        assert!(text.contains("API Layer"), "{text}");
        assert!(text.contains("Client") && text.contains("Auth?"), "{text}");
        assert!(text.contains("Service") && text.contains("Error Log"), "{text}");
        assert!(text.contains("HTTP") && text.contains("Yes") && text.contains("No"), "{text}");
        assert!(text.contains('▼'), "expected downward arrows:\n{text}");

        // Verify LR, RL, and BT all render cleanly without panics.
        for dir in [Direction::Lr, Direction::Rl, Direction::Bt] {
            let cfg = MermaidConfig {
                direction: Some(dir),
                ..MermaidConfig::default()
            };
            let dir_art = render_mermaid("graph TD\nA[Start] --> B[End]", &cfg).unwrap();
            let s = dir_art.plain.join("\n");
            assert!(s.contains("Start") && s.contains("End"), "{dir:?}:\n{s}");
        }
    }

    #[test]
    fn renders_sequence_diagram_with_notes_and_control_blocks() {
        let src = r#"
sequenceDiagram
    autonumber
    participant C as Client
    participant S as Server
    C->>S: Request
    Note over C,S: TLS Handshake
    alt Cache Hit
        S-->>C: 200 OK
    else Cache Miss
        S->>S: Compute
        S-->>C: 200 Fresh
    end
    loop Heartbeat
        C->>S: Ping
    end
"#;
        let art = render_mermaid(src, &MermaidConfig::default()).unwrap();
        assert_eq!(art.kind, DiagramKind::Sequence);
        assert!(art.warnings.is_empty(), "warnings: {:?}", art.warnings);
        let text = art.plain.join("\n");
        assert!(text.contains("Client") && text.contains("Server"), "{text}");
        assert!(text.contains("1. Request"), "{text}");
        assert!(text.contains("TLS Handshake"), "{text}");
        assert!(text.contains("alt: Cache Hit") && text.contains("[else: Cache Miss]"), "{text}");
        assert!(text.contains("loop: Heartbeat"), "{text}");
        assert!(text.contains("Compute"), "{text}");
    }

    #[test]
    fn renders_state_class_and_er_diagrams() {
        let state_src = "stateDiagram-v2\n[*] --> Idle\nIdle --> Running : start\nRunning --> [*]";
        let st = render_mermaid(state_src, &MermaidConfig::default()).unwrap();
        assert_eq!(st.kind, DiagramKind::State);
        let st_txt = st.plain.join("\n");
        assert!(st_txt.contains("Idle") && st_txt.contains("Running") && st_txt.contains("start"), "{st_txt}");

        let cls_src = r#"
classDiagram
    class Animal {
        +string name
        +speak() void
    }
    class Dog {
        +bark() void
    }
    Animal <|-- Dog : inherits
"#;
        let cl = render_mermaid(cls_src, &MermaidConfig::default()).unwrap();
        assert_eq!(cl.kind, DiagramKind::Class);
        let cl_txt = cl.plain.join("\n");
        assert!(cl_txt.contains("Animal") && cl_txt.contains("Dog") && cl_txt.contains("+speak() void"), "{cl_txt}");

        let er_src = r#"
erDiagram
    CUSTOMER {
        int id PK
        string email
    }
    ORDER {
        int id PK
    }
    CUSTOMER ||--o{ ORDER : places
"#;
        let er = render_mermaid(er_src, &MermaidConfig::default()).unwrap();
        assert_eq!(er.kind, DiagramKind::Er);
        let er_txt = er.plain.join("\n");
        assert!(er_txt.contains("CUSTOMER") && er_txt.contains("ORDER") && er_txt.contains("places"), "{er_txt}");
    }

    #[test]
    fn mermaid_hook_handles_width_overflow_fallback_and_clean_copy_spans() {
        let theme = Theme::metis_default();
        let hooks = MermaidMarkdownHooks::default();
        let src = "graph LR\n  Alpha[First Step] --> Beta[Second Step]\n";
        let md = format!("Intro\n\n```mermaid\n{src}```\n\nOutro\n");

        // Wide viewport renders diagram and copies clean original Mermaid source without box chars!
        let wide_rows = render_markdown(&md, 80, &theme, &MarkdownOptions::default(), &hooks);
        let wide_plain: String = wide_rows.iter().map(StyledRow::plain_text).collect::<Vec<_>>().join("\n");
        assert!(wide_plain.contains("First Step") && wide_plain.contains("┌"), "{wide_plain}");
        let copied = SelectionExtractor::extract(&wide_rows, SelectionRange::new(0, 0, wide_rows.len() - 1, 80)).unwrap();
        assert!(copied.contains("graph LR"), "{copied}");
        assert!(copied.contains("Alpha[First Step] --> Beta[Second Step]"), "{copied}");
        assert!(!copied.contains('┌') && !copied.contains('│'), "box chrome leaked into copy: {copied:?}");

        // Narrow viewport triggers graceful width-overflow fallback + warning banner (excluded from copy!).
        let narrow_rows = render_markdown(&md, 20, &theme, &MarkdownOptions::default(), &hooks);
        let narrow_plain: String = narrow_rows.iter().map(StyledRow::plain_text).collect::<Vec<_>>().join(" ");
        assert!(narrow_plain.contains("Mermaid diagram not") && narrow_plain.contains("needs"), "{narrow_plain}");
        assert!(narrow_rows.iter().all(|r| r.display_width() <= 20));
        let narrow_copy = SelectionExtractor::extract(&narrow_rows, SelectionRange::new(0, 0, narrow_rows.len() - 1, 80)).unwrap();
        assert!(narrow_copy.contains("Alpha[First Step] --> Beta[Second Step]"), "{narrow_copy:?}");
        assert!(!narrow_copy.contains("Mermaid diagram not"), "warning leaked into copy: {narrow_copy:?}");
    }

    #[test]
    fn non_ascii_cjk_node_and_participant_ids_never_panic_on_utf8_boundaries() {
        // 3-byte UTF-8 CJK IDs hit byte lengths 5/6/8/9 in keyword checks (class/style/note /title /etc.).
        let flow = "flowchart LR\n用户[客户端] -->|请求| 服务[后端]\n服务 -->|响应| 数据库\n";
        let f_art = render_mermaid(flow, &MermaidConfig::default()).unwrap();
        let f_txt = f_art.plain.join("\n");
        assert!(f_txt.contains("客户端") && f_txt.contains("后端") && f_txt.contains("数据库"), "{f_txt}");
        assert!(f_art.warnings.is_empty(), "{:?}", f_art.warnings);

        let seq = "sequenceDiagram\n用户->>服务: 测试请求\n服务-->>用户: 返回成功\n";
        let s_art = render_mermaid(seq, &MermaidConfig::default()).unwrap();
        let s_txt = s_art.plain.join("\n");
        assert!(s_txt.contains("用户") && s_txt.contains("服务") && s_txt.contains("测试请求"), "{s_txt}");
        assert!(s_art.warnings.is_empty(), "{:?}", s_art.warnings);

        let st = "stateDiagram-v2\n[*] --> 空闲\n空闲 --> 运行 : 启动\n";
        let st_art = render_mermaid(st, &MermaidConfig::default()).unwrap();
        let st_txt = st_art.plain.join("\n");
        assert!(st_txt.contains("空闲") && st_txt.contains("运行") && st_txt.contains("启动"), "{st_txt}");
    }
}
