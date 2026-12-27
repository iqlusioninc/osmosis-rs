//! Osmosis v33 module logic over a read-only view of committed state.

pub mod fees;
pub mod pools;

/// Reads at one state height. Only a missing key returns Ok(None).
pub trait Store {
    /// A failed read or invalid proof must return an error.
    fn get(&self, store: &str, key: &[u8]) -> anyhow::Result<Option<Vec<u8>>>;
}
