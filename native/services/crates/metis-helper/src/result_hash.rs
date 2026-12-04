use sha2::{Digest, Sha256};

pub fn hash_tool_result(tool_name: &str, result_text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(tool_name.as_bytes());
    hasher.update(b"\0");
    hasher.update(result_text.as_bytes());
    format!("exact-v1:{:x}", hasher.finalize())
}
