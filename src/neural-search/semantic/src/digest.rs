use ring::digest::{Context, SHA256};

pub(crate) struct Sha256(Context);

impl Sha256 {
    #[inline]
    pub(crate) fn new() -> Self {
        Self(Context::new(&SHA256))
    }

    #[inline]
    pub(crate) fn update(&mut self, data: &[u8]) {
        self.0.update(data);
    }

    #[inline]
    pub(crate) fn finalize(self) -> [u8; 32] {
        self.0
            .finish()
            .as_ref()
            .try_into()
            .expect("SHA-256 digest is 32 bytes")
    }
}

#[inline]
pub(crate) fn sha256(data: &[u8]) -> [u8; 32] {
    ring::digest::digest(&SHA256, data)
        .as_ref()
        .try_into()
        .expect("SHA-256 digest is 32 bytes")
}

#[cfg(test)]
mod tests {
    use super::{Sha256, sha256};

    fn hex(bytes: [u8; 32]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn sha256_matches_fips_vectors() {
        assert_eq!(
            hex(sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex(sha256(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn streaming_sha256_matches_oneshot_across_block_boundaries() {
        for len in [0usize, 1, 55, 56, 63, 64, 65, 127, 128, 1000, 131072] {
            let data: Vec<u8> = (0..len)
                .map(|i| (i.wrapping_mul(31) & 0xff) as u8)
                .collect();
            let expected = sha256(&data);
            let mut hasher = Sha256::new();
            for chunk in data.chunks(19) {
                hasher.update(chunk);
            }
            assert_eq!(hasher.finalize(), expected, "mismatch at len={len}");
        }
    }
}
