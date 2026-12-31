//! Canonical SDK coin and message encodings shared by queries and replay.

use anyhow::{Result, ensure};
use cosmos_sdk_math::Int;
use prost::Message;

pub(crate) fn decode<M: Message + Default>(bytes: &[u8]) -> Result<M> {
    let record = M::decode(bytes)?;
    // Refuse to drop unmodeled fields when writing the record back.
    ensure!(
        record.encode_to_vec() == bytes,
        "noncanonical or unsupported {} fields",
        std::any::type_name::<M>()
    );
    Ok(record)
}

pub(crate) fn amount(value: &[u8]) -> Result<Int> {
    Ok(cosmos_sdk_coins::bank::canonical_amount(value)?)
}

#[derive(Clone, Message)]
pub(crate) struct Coin {
    #[prost(string, tag = "1")]
    pub(crate) denom: String,
    #[prost(bytes, tag = "2")]
    pub(crate) amount: Vec<u8>,
}

#[cfg(feature = "wasm-runtime")]
#[derive(Clone, Message)]
pub(crate) struct DenomAuthorityMetadata {
    // gogoproto treats this string as bytes. Query JSON escapes each invalid byte.
    #[prost(bytes, tag = "1")]
    pub(crate) admin: Vec<u8>,
}
