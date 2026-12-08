//! One way to hash a prompt or a check, so the two digests have the same shape: `"<name>:<64 hex>"`.

use sha2::{Digest, Sha256};

pub(crate) struct Digester(Sha256);

impl Digester {
    pub(crate) fn new() -> Digester {
        Digester(Sha256::new())
    }

    /// Label and text are both length-prefixed, so `("ab", "c")` and `("a", "bc")` hash apart.
    pub(crate) fn text(&mut self, label: &str, text: &str) {
        for part in [label, text] {
            self.0.update(part.len().to_le_bytes());
            self.0.update(part.as_bytes());
        }
    }

    pub(crate) fn finish(self, name: &str) -> String {
        let hex: String = self.0.finalize().iter().map(|b| format!("{b:02x}")).collect();
        format!("{name}:{hex}")
    }
}
