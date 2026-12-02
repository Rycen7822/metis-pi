use anyhow::{Context, Result};
use tree_sitter::{Node, Parser};

pub struct BashParser {
    parser: Parser,
}

impl BashParser {
    pub fn new() -> Result<Self> {
        let mut parser = Parser::new();
        parser
            .set_language(&tree_sitter_bash::LANGUAGE.into())
            .context("failed to load tree-sitter-bash language")?;
        Ok(Self { parser })
    }

    /// Faithfully replicates `src/execution/shell/bash.ts`:
    /// `tryParseWordOnlyCommandsSequence` + `parsePlainCommandFromNode` +
    /// `parseDoubleQuotedString` + `parseRawString`.
    pub fn parse_plain_commands(&mut self, script: &str) -> Option<Vec<Vec<String>>> {
        let tree = self.parser.parse(script, None)?;
        let root = tree.root_node();
        if root.has_error() {
            return None;
        }

        let mut command_nodes: Vec<Node<'_>> = Vec::new();
        let mut stack: Vec<Node<'_>> = vec![root];

        while let Some(node) = stack.pop() {
            let kind = node.kind();
            if node.is_named() {
                if !is_allowed_kind(kind) {
                    return None;
                }
                if kind == "command" {
                    command_nodes.push(node);
                }
            } else if !is_allowed_punctuation(kind) && !kind.trim().is_empty() {
                return None;
            }

            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                stack.push(child);
            }
        }

        command_nodes.sort_by_key(|node| node.start_byte());
        let bytes = script.as_bytes();
        let mut commands = Vec::with_capacity(command_nodes.len());
        for node in command_nodes {
            let parsed = parse_plain_command_from_node(node, bytes)?;
            commands.push(parsed);
        }
        Some(commands)
    }
}

fn is_allowed_kind(kind: &str) -> bool {
    matches!(
        kind,
        "program"
            | "list"
            | "pipeline"
            | "command"
            | "command_name"
            | "word"
            | "string"
            | "string_content"
            | "raw_string"
            | "number"
            | "concatenation"
    )
}

fn is_allowed_punctuation(kind: &str) -> bool {
    matches!(kind, "&&" | "||" | ";" | "|" | "\"" | "'")
}

fn parse_plain_command_from_node(command: Node<'_>, bytes: &[u8]) -> Option<Vec<String>> {
    if command.kind() != "command" {
        return None;
    }

    let mut words = Vec::new();
    let mut cursor = command.walk();
    for child in command.named_children(&mut cursor) {
        match child.kind() {
            "command_name" => {
                let word_node = child.named_child(0)?;
                if word_node.kind() != "word" {
                    return None;
                }
                words.push(word_node.utf8_text(bytes).ok()?.to_owned());
            }
            "word" | "number" => {
                words.push(child.utf8_text(bytes).ok()?.to_owned());
            }
            "string" => {
                words.push(parse_double_quoted_string(child, bytes)?);
            }
            "raw_string" => {
                words.push(parse_raw_string(child, bytes)?);
            }
            "concatenation" => {
                let mut concatenated = String::new();
                let mut part_cursor = child.walk();
                for part in child.named_children(&mut part_cursor) {
                    match part.kind() {
                        "word" | "number" => {
                            concatenated.push_str(part.utf8_text(bytes).ok()?);
                        }
                        "string" => {
                            concatenated.push_str(&parse_double_quoted_string(part, bytes)?);
                        }
                        "raw_string" => {
                            concatenated.push_str(&parse_raw_string(part, bytes)?);
                        }
                        _ => return None,
                    }
                }
                if concatenated.is_empty() {
                    return None;
                }
                words.push(concatenated);
            }
            _ => return None,
        }
    }

    Some(words)
}

fn parse_double_quoted_string(node: Node<'_>, bytes: &[u8]) -> Option<String> {
    if node.kind() != "string" {
        return None;
    }
    let mut cursor = node.walk();
    for part in node.named_children(&mut cursor) {
        if part.kind() != "string_content" {
            return None;
        }
    }
    let raw = node.utf8_text(bytes).ok()?;
    if raw.len() < 2 || !raw.starts_with('"') || !raw.ends_with('"') {
        return None;
    }
    Some(raw[1..raw.len() - 1].to_owned())
}

fn parse_raw_string(node: Node<'_>, bytes: &[u8]) -> Option<String> {
    if node.kind() != "raw_string" {
        return None;
    }
    let raw = node.utf8_text(bytes).ok()?;
    if raw.len() < 2 || !raw.starts_with('\'') || !raw.ends_with('\'') {
        return None;
    }
    Some(raw[1..raw.len() - 1].to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(script: &str) -> Option<Vec<Vec<String>>> {
        let mut p = BashParser::new().unwrap();
        p.parse_plain_commands(script)
    }

    #[test]
    fn parses_plain_commands_lists_pipelines_quotes_and_concatenations() {
        assert_eq!(
            parse("git status -sb"),
            Some(vec![vec!["git".into(), "status".into(), "-sb".into()]])
        );
        assert_eq!(
            parse("cd src && ls -la || echo 'fallback'; cat \"a b\" | head -n 20"),
            Some(vec![
                vec!["cd".into(), "src".into()],
                vec!["ls".into(), "-la".into()],
                vec!["echo".into(), "fallback".into()],
                vec!["cat".into(), "a b".into()],
                vec!["head".into(), "-n".into(), "20".into()],
            ])
        );
        assert_eq!(
            parse("rg --glob='*.ts' \"foo\"bar/baz"),
            Some(vec![vec![
                "rg".into(),
                "--glob=*.ts".into(),
                "foobar/baz".into(),
            ]])
        );
        assert_eq!(parse(""), Some(vec![]));
    }

    #[test]
    fn rejects_redirections_expansions_subshells_and_syntax_errors() {
        assert_eq!(parse("echo hi > out.txt"), None);
        assert_eq!(parse("echo $HOME"), None);
        assert_eq!(parse("echo \"hello $USER\""), None);
        assert_eq!(parse("echo $(pwd)"), None);
        assert_eq!(parse("(cd src && ls)"), None);
        assert_eq!(parse("FOO=bar ls"), None);
        assert_eq!(parse("echo 'unterminated"), None);
        assert_eq!(parse("\"ls\" -la"), None);
    }
}
