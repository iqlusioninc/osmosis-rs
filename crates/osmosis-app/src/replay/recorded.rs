//! Offline RPC responses used by the signed replay tests.

use anyhow::{Context as _, Result};
use osmosis_verify::source::Source;
use serde_json::Value;

pub(super) struct Recording(pub(super) serde_json::Map<String, Value>);

impl Source for Recording {
    fn get(&self, path: &str) -> Result<Value> {
        self.0
            .get(path)
            .cloned()
            .with_context(|| format!("missing proof {path}"))
    }
}
