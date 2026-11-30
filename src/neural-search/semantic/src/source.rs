mod codechunker;
pub(crate) mod rg_input;
pub(crate) mod snapshot;
pub(crate) mod splitter;

use crate::Result;
use sha2::{Digest, Sha256};
use std::path::Path;

pub struct SourceContents {
    pub text: String,
    pub starts: Vec<usize>,
    pub digest: [u8; 32],
    pub binary: bool,
}
impl SourceContents {
    pub fn read(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path)?;
        let digest = Sha256::digest(&bytes).into();
        if bytes.contains(&0) {
            return Ok(Self {
                text: String::new(),
                starts: vec![0],
                digest,
                binary: true,
            });
        }
        Ok(Self::from_text_bytes(bytes, digest))
    }
    // Callers already classified these bytes as non-binary; do not scan for NUL twice.
    pub fn from_text_bytes(bytes: Vec<u8>, digest: [u8; 32]) -> Self {
        let text = String::from_utf8(bytes)
            .unwrap_or_else(|error| String::from_utf8_lossy(error.as_bytes()).into_owned());
        let text = if text.as_bytes().contains(&b'\r') {
            let mut normalized = String::with_capacity(text.len());
            let mut chars = text.chars().peekable();
            while let Some(c) = chars.next() {
                if c == '\r' {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    normalized.push('\n');
                } else {
                    normalized.push(c);
                }
            }
            normalized
        } else {
            text
        };
        let mut starts = vec![0];
        for (at, _) in text.match_indices('\n') {
            starts.push(at + 1);
        }
        if starts.last().copied() != Some(text.len()) {
            starts.push(text.len());
        }
        Self {
            text,
            starts,
            digest,
            binary: false,
        }
    }
    pub fn lines(&self) -> usize {
        self.starts.len() - 1
    }
    pub fn part(&self, start: usize, end: usize) -> Result<&str> {
        if start == 0 || end < start || end >= self.starts.len() {
            return Err("invalid source line range".into());
        }
        Ok(&self.text[self.starts[start - 1]..self.starts[end]])
    }
    pub fn resident_bytes(&self) -> usize {
        self.text.capacity() + self.starts.capacity() * std::mem::size_of::<usize>()
    }
}
pub(crate) fn is_prose(path: &str) -> bool {
    let extension = Path::new(path)
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    matches!(
        extension.as_str(),
        "md" | "mdx" | "txt" | "rst" | "adoc" | "org" | "text"
    )
}
