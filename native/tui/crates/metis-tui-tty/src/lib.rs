//! Thin platform TTY backend, ConPTY chunked writer, and VT/Kitty input engine.

pub mod platform;
pub mod protocol;
pub mod stdin_buffer;
pub mod writer;
