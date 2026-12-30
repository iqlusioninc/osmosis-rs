//! Osmosis v33's custom token factory messenger.

use anyhow::{Result, bail, ensure};
use cosmos_sdk_json::decode::{Kind, ascii_field_index, parse};
use cosmos_sdk_math::Int;
use osmosis_state::OrderedStore;

use crate::replay::registration::Create;

const BINDINGS: [(&str, &[&str]); 4] = [
    ("create_denom", &["subdenom"]),
    ("mint_tokens", &["denom", "mint_to_address", "amount"]),
    ("change_admin", &["denom", "new_admin_address"]),
    ("burn_tokens", &["denom", "burn_from_address", "amount"]),
];

#[derive(Default)]
struct Fields {
    denom: String,
    address: String,
    amount: Option<Int>,
}

fn binding(raw: &[u8]) -> Result<(usize, Fields)> {
    let value = parse(raw).map_err(anyhow::Error::msg)?;
    let Kind::Object(members) = &value.kind else {
        bail!("expected an Osmosis custom message object");
    };
    let mut branches: [Option<Fields>; 4] = Default::default();
    for (name, value) in members {
        let Some(index) = ascii_field_index(name, BINDINGS.iter().map(|(tag, _)| *tag)) else {
            continue;
        };
        let fields = match &value.kind {
            Kind::Null => {
                branches[index] = None;
                continue;
            }
            Kind::Object(fields) => fields,
            _ => bail!("expected a custom token factory message object"),
        };
        // Decoding a second non-null object merges into the Go pointer.
        let branch = branches[index].get_or_insert_with(Fields::default);
        for (key, value) in fields {
            match ascii_field_index(key, BINDINGS[index].1.iter().copied()) {
                Some(2) => branch.amount = Some(Int::from_json(&raw[value.span.clone()])?),
                Some(field) => match &value.kind {
                    Kind::Null => {}
                    Kind::String(text) if field == 0 => branch.denom.clone_from(text),
                    Kind::String(text) => branch.address.clone_from(text),
                    _ => bail!("expected a string in a custom token factory message"),
                },
                None => {}
            }
        }
    }
    // The decorator decodes every recognized member before selecting a
    // branch. Field order in the JSON does not determine dispatch order.
    branches
        .into_iter()
        .enumerate()
        .find_map(|(index, fields)| fields.map(|fields| (index, fields)))
        .ok_or_else(|| anyhow::anyhow!("unsupported custom contract message"))
}

impl<S: OrderedStore> super::Dispatch<'_, '_, S> {
    pub(super) fn factory_custom(&mut self, contract: &str, raw: &[u8]) -> Result<()> {
        let (branch, fields) = binding(raw)?;
        ensure!(
            branch == 0,
            "unsupported custom contract message {}",
            BINDINGS[branch].0
        );
        let message = Create::new(contract, fields.denom);
        message.validate()?;
        // The custom messenger calls the keeper directly. The contract
        // supplies the sender and no SDK response is returned.
        self.create_denom(&message)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context as _;

    #[test]
    fn custom_json_merges_pointer_fields_and_null_clears_the_pointer() -> Result<()> {
        let mixed = br#"{
            "mint_tokens":{"denom":"factory/a/b","amount":"12"},
            "create_denom":{"subdenom":"discarded"},
            "CREATE_DENOM":null,
            "MINT_TOKENS":{"mint_to_address":"recipient","denom":null}
        }"#;
        let (branch, fields) = binding(mixed)?;
        assert_eq!(BINDINGS[branch].0, "mint_tokens");
        assert_eq!(fields.denom, "factory/a/b");
        assert_eq!(fields.address, "recipient");
        assert_eq!(fields.amount.context("missing amount")?.to_string(), "12");
        Ok(())
    }

    #[test]
    fn custom_json_validates_all_known_branches_before_dispatch() {
        let invalid = br#"{"create_denom":{"subdenom":"valid"},"mint_tokens":{"amount":12}}"#;
        assert!(binding(invalid).is_err());
        let unknown = br#"{"not_a_binding":{"amount":12}}"#;
        assert!(binding(unknown).is_err());
    }

    #[test]
    fn custom_json_bounds_the_depth_even_in_an_unknown_field() {
        let nesting = cosmos_sdk_json::decode::MAX_NESTING_DEPTH;
        let raw = format!(
            r#"{{"create_denom":{{"subdenom":"valid"}},"unknown":{}0{}}}"#,
            "[".repeat(nesting),
            "]".repeat(nesting)
        );
        assert!(binding(raw.as_bytes()).is_err());
    }
}
