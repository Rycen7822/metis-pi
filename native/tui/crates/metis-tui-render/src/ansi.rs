use crate::provenance::{CopySpanKind, RowBreakKind, StyledRow, StyledSpan, clip_styled_spans};
use crate::text::{TAB_SPACES, sanitize_osc8_url};
use crate::theme::{Color, Modifiers, Style};

pub fn parse_ansi_line(input: &str, base_style: Style) -> StyledRow {
    parse_ansi_line_with_break(input, base_style, RowBreakKind::HardNewline, None, true)
}

pub fn parse_ansi_line_clipped(
    input: &str,
    base_style: Style,
    max_width: usize,
    copyable: bool,
) -> StyledRow {
    parse_ansi_line_with_break(
        input,
        base_style,
        RowBreakKind::HardNewline,
        Some(max_width),
        copyable,
    )
}

pub fn parse_ansi_lines(
    lines: &[String],
    max_width: usize,
    base_style: Style,
    copyable: bool,
) -> Vec<StyledRow> {
    let flat: Vec<&str> = lines
        .iter()
        .flat_map(|line| line.split('\n').map(|s| s.strip_suffix('\r').unwrap_or(s)))
        .collect();
    let last = flat.len().saturating_sub(1);
    flat.iter()
        .enumerate()
        .map(|(i, line)| {
            let brk = if i == last {
                RowBreakKind::BlockBoundary
            } else {
                RowBreakKind::HardNewline
            };
            parse_ansi_line_with_break(line, base_style, brk, Some(max_width), copyable)
        })
        .collect()
}

fn parse_ansi_line_with_break(
    input: &str,
    base_style: Style,
    line_break: RowBreakKind,
    max_width: Option<usize>,
    copyable: bool,
) -> StyledRow {
    let bytes = input.as_bytes();
    let mut i = 0usize;
    let mut style = base_style;
    let mut active_link: Option<String> = None;
    let mut spans: Vec<StyledSpan> = Vec::new();
    let mut buf = String::new();

    let flush = |buf: &mut String,
                 spans: &mut Vec<StyledSpan>,
                 cur_style: Style,
                 cur_link: &Option<String>| {
        if buf.is_empty() {
            return;
        }
        let text = std::mem::take(buf);
        let span = match cur_link {
            Some(url) => StyledSpan::with_hyperlink(text, cur_style, url.clone()),
            None => StyledSpan::new(text, cur_style),
        };
        if let Some(prev) = spans.last_mut()
            && prev.style == span.style
            && prev.hyperlink == span.hyperlink
        {
            prev.text.push_str(&span.text);
        } else {
            spans.push(span);
        }
    };

    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1b {
            flush(&mut buf, &mut spans, style, &active_link);
            if i + 1 >= bytes.len() {
                break;
            }
            match bytes[i + 1] {
                b'[' => {
                    let start = i + 2;
                    let mut j = start;
                    while j < bytes.len() && !(0x40..=0x7e).contains(&bytes[j]) {
                        j += 1;
                    }
                    if j < bytes.len() {
                        if bytes[j] == b'm' {
                            apply_sgr(&input[start..j], base_style, &mut style);
                        }
                        i = j + 1;
                    } else {
                        i = bytes.len();
                    }
                }
                b']' => {
                    let start = i + 2;
                    let (end, next) = scan_st_terminated(bytes, start);
                    if let Some(body) = input.get(start..end)
                        && let Some(rest) = body.strip_prefix("8;")
                        && let Some((_, url)) = rest.split_once(';')
                    {
                        let clean = sanitize_osc8_url(url);
                        active_link = (!clean.is_empty()).then_some(clean);
                    }
                    i = next;
                }
                b'P' | b'_' | b'^' | b'X' => {
                    let (_, next) = scan_st_terminated(bytes, i + 2);
                    i = next;
                }
                0x20..=0x2f => {
                    let mut j = i + 2;
                    while j < bytes.len() && (0x20..=0x2f).contains(&bytes[j]) {
                        j += 1;
                    }
                    i = advance_one_char(input, j);
                }
                _ => {
                    i = advance_one_char(input, i + 1);
                }
            }
            continue;
        }
        if b == b'\t' {
            buf.push_str(TAB_SPACES);
            i += 1;
            continue;
        }
        if b == b'\n' || b == b'\r' {
            if !buf.ends_with(' ') && (!buf.is_empty() || !spans.is_empty()) {
                buf.push(' ');
            }
            i += 1;
            continue;
        }
        if b < 0x20 || b == 0x7f {
            i += 1;
            continue;
        }
        if b < 0x80 {
            buf.push(b as char);
            i += 1;
            continue;
        }
        let ch = input[i..].chars().next().unwrap_or('\u{FFFD}');
        let ch_len = ch.len_utf8();
        if (0x80..=0x9f).contains(&(ch as u32)) {
            if ch == '\u{009B}' {
                flush(&mut buf, &mut spans, style, &active_link);
                let mut j = i + ch_len;
                while j < bytes.len() && !(0x40..=0x7e).contains(&bytes[j]) {
                    j += 1;
                }
                i = if j < bytes.len() { j + 1 } else { bytes.len() };
                continue;
            }
            i += ch_len;
            continue;
        }
        buf.push(ch);
        i += ch_len;
    }
    flush(&mut buf, &mut spans, style, &active_link);

    trim_default_bg_trailing_spaces(&mut spans);
    let final_spans = match max_width {
        Some(w) => clip_styled_spans(&spans, w),
        None => spans,
    };

    if !copyable {
        return StyledRow::decoration(final_spans, line_break);
    }
    if final_spans.is_empty() {
        return StyledRow::empty_logical(line_break);
    }
    let parts = final_spans
        .into_iter()
        .map(|span| {
            let text = span.text.clone();
            let byte_end = text.len();
            (
                span,
                CopySpanKind::LogicalRange {
                    text,
                    byte_start: 0,
                    byte_end,
                },
            )
        })
        .collect();
    StyledRow::from_parts(parts, line_break)
}

fn trim_default_bg_trailing_spaces(spans: &mut Vec<StyledSpan>) {
    while let Some(last) = spans.last_mut() {
        if last.style.bg != Color::Default || last.hyperlink.is_some() {
            break;
        }
        let trimmed_len = last.text.trim_end_matches(' ').len();
        if trimmed_len == 0 {
            spans.pop();
        } else {
            last.text.truncate(trimmed_len);
            break;
        }
    }
}

fn advance_one_char(input: &str, idx: usize) -> usize {
    if idx >= input.len() {
        return input.len();
    }
    match input.get(idx..).and_then(|s| s.chars().next()) {
        Some(ch) => idx + ch.len_utf8(),
        None => {
            let mut k = idx + 1;
            while k < input.len() && !input.is_char_boundary(k) {
                k += 1;
            }
            k
        }
    }
}

fn scan_st_terminated(bytes: &[u8], start: usize) -> (usize, usize) {
    let mut j = start;
    while j < bytes.len() {
        if bytes[j] == 0x07 {
            return (j, j + 1);
        }
        if bytes[j] == 0x1b && j + 1 < bytes.len() && bytes[j + 1] == b'\\' {
            return (j, j + 2);
        }
        if bytes[j] == 0xc2 && j + 1 < bytes.len() && bytes[j + 1] == 0x9c {
            return (j, j + 2);
        }
        j += 1;
    }
    (bytes.len(), bytes.len())
}

fn apply_sgr(params_str: &str, base_style: Style, style: &mut Style) {
    if params_str.is_empty() {
        *style = base_style;
        return;
    }
    let parts: Vec<&str> = params_str.split(';').collect();
    let mut idx = 0usize;
    while idx < parts.len() {
        let part = parts[idx];
        if part.contains(':') {
            apply_colon_sgr(part, style);
            idx += 1;
            continue;
        }
        let code = if part.is_empty() {
            0u16
        } else {
            match part.parse::<u16>() {
                Ok(n) => n,
                Err(_) => {
                    idx += 1;
                    continue;
                }
            }
        };
        match code {
            0 => *style = base_style,
            1 => style.modifiers = style.modifiers.union(Modifiers::BOLD),
            2 => style.modifiers = style.modifiers.union(Modifiers::DIM),
            3 => style.modifiers = style.modifiers.union(Modifiers::ITALIC),
            4 => style.modifiers = style.modifiers.union(Modifiers::UNDERLINE),
            5 => style.modifiers = style.modifiers.union(Modifiers::BLINK),
            7 => style.modifiers = style.modifiers.union(Modifiers::REVERSE),
            8 => style.modifiers = style.modifiers.union(Modifiers::HIDDEN),
            9 => style.modifiers = style.modifiers.union(Modifiers::STRIKETHROUGH),
            22 => {
                style.modifiers = style
                    .modifiers
                    .difference(Modifiers::BOLD.union(Modifiers::DIM));
            }
            23 => style.modifiers = style.modifiers.difference(Modifiers::ITALIC),
            24 => style.modifiers = style.modifiers.difference(Modifiers::UNDERLINE),
            25 => style.modifiers = style.modifiers.difference(Modifiers::BLINK),
            27 => style.modifiers = style.modifiers.difference(Modifiers::REVERSE),
            28 => style.modifiers = style.modifiers.difference(Modifiers::HIDDEN),
            29 => style.modifiers = style.modifiers.difference(Modifiers::STRIKETHROUGH),
            30..=37 => style.fg = Color::Ansi16((code - 30) as u8),
            39 => style.fg = base_style.fg,
            40..=47 => style.bg = Color::Ansi16((code - 40) as u8),
            49 => style.bg = base_style.bg,
            90..=97 => style.fg = Color::Ansi16((code - 90 + 8) as u8),
            100..=107 => style.bg = Color::Ansi16((code - 100 + 8) as u8),
            38 | 48 => {
                let is_fg = code == 38;
                if idx + 1 < parts.len() {
                    match parts[idx + 1].parse::<u16>().ok() {
                        Some(5) if idx + 2 < parts.len() => {
                            if let Ok(n) = parts[idx + 2].parse::<u8>() {
                                let c = Color::Indexed256(n);
                                if is_fg {
                                    style.fg = c;
                                } else {
                                    style.bg = c;
                                }
                            }
                            idx += 3;
                            continue;
                        }
                        Some(2) if idx + 4 < parts.len() => {
                            if let (Ok(r), Ok(g), Ok(b)) = (
                                parts[idx + 2].parse::<u8>(),
                                parts[idx + 3].parse::<u8>(),
                                parts[idx + 4].parse::<u8>(),
                            ) {
                                let c = Color::Rgb(r, g, b);
                                if is_fg {
                                    style.fg = c;
                                } else {
                                    style.bg = c;
                                }
                            }
                            idx += 5;
                            continue;
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        idx += 1;
    }
}

fn apply_colon_sgr(part: &str, style: &mut Style) {
    let subs: Vec<&str> = part.split(':').collect();
    let Some(first) = subs.first().and_then(|s| s.parse::<u16>().ok()) else {
        return;
    };
    if first != 38 && first != 48 {
        return;
    }
    let is_fg = first == 38;
    let mode = subs.get(1).and_then(|s| s.parse::<u16>().ok());
    let color = match mode {
        Some(5) => subs.get(2).and_then(|s| s.parse::<u8>().ok()).map(Color::Indexed256),
        Some(2) => {
            let offset = if subs.len() >= 6 { 3 } else { 2 };
            match (
                subs.get(offset).and_then(|s| s.parse::<u8>().ok()),
                subs.get(offset + 1).and_then(|s| s.parse::<u8>().ok()),
                subs.get(offset + 2).and_then(|s| s.parse::<u8>().ok()),
            ) {
                (Some(r), Some(g), Some(b)) => Some(Color::Rgb(r, g, b)),
                _ => None,
            }
        }
        _ => None,
    };
    if let Some(c) = color {
        if is_fg {
            style.fg = c;
        } else {
            style.bg = c;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provenance::{SelectionExtractor, SelectionRange};

    #[test]
    fn parses_sgr_truecolor_256_modifiers_osc8_and_strips_dangerous_escapes() {
        let raw = "\x1b[1;38;2;10;20;30;48;5;236mHello\x1b[22;39m \x1b]8;;https://example.com\x07link\x1b]8;;\x07\x1b]52;c;ZXZpbA==\x07\x1b[2J!";
        let row = parse_ansi_line(raw, Style::new());
        assert_eq!(row.plain_text(), "Hello link!");
        assert_eq!(row.cells[0].text, "Hello");
        assert_eq!(row.cells[0].style.fg, Color::Rgb(10, 20, 30));
        assert_eq!(row.cells[0].style.bg, Color::Indexed256(236));
        assert!(row.cells[0].style.modifiers.contains(Modifiers::BOLD));
        let link_span = row.cells.iter().find(|s| s.text == "link").expect("link span");
        assert_eq!(link_span.hyperlink.as_deref(), Some("https://example.com"));
        let copied = SelectionExtractor::extract(&[row], SelectionRange::new(0, 0, 0, 20));
        assert_eq!(copied.as_deref(), Some("Hello link!"));
    }

    #[test]
    fn preserves_non_default_bg_padding_but_trims_default_bg_trailing_spaces() {
        let plain = "\x1b[38;5;140m[canary]\x1b[39m          ";
        let row_plain = parse_ansi_line(plain, Style::new());
        assert_eq!(row_plain.plain_text(), "[canary]");

        let boxed = "\x1b[48;2;30;50;40m ok   \x1b[49m   ";
        let row_box = parse_ansi_line(boxed, Style::new());
        assert_eq!(row_box.plain_text(), " ok   ");
        assert_eq!(row_box.cells[0].style.bg, Color::Rgb(30, 50, 40));
    }

    #[test]
    fn parse_ansi_lines_splits_embedded_newlines_and_clips_width() {
        let lines = vec!["\x1b[32mline1\nline2\r\nline3\x1b[39m".to_string()];
        let rows = parse_ansi_lines(&lines, 4, Style::new(), true);
        let texts: Vec<String> = rows.iter().map(|r| r.plain_text()).collect();
        assert_eq!(texts, vec!["line", "line", "line"]);
        assert_eq!(rows[0].cells[0].style.fg, Color::Ansi16(2));
    }

    #[test]
    fn handles_multibyte_utf8_after_escape_without_panicking() {
        assert_eq!(parse_ansi_line("\x1b中ok", Style::new()).plain_text(), "ok");
        assert_eq!(parse_ansi_line("\x1b 中ok", Style::new()).plain_text(), "ok");
    }
}
