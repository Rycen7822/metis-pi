//! Shared zero-copy mmap, WordPiece tokenizer, and FP16 SIMD primitives for local encoders.
pub mod fp16;
pub mod mmap;
pub mod wordpiece;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
