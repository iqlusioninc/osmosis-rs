//! Osmosis v33 CustomQuerier and the wasmvm RustQuery result boundary.

use anyhow::{Result, bail};
use cosmos_sdk_gas::GasConfig;
use cosmos_sdk_json::structure::Fail;
use cosmos_sdk_store::tokenfactory as keys;
use cosmos_sdk_types::{DenomRules, address::bech32, tokenfactory};
use cosmos_sdk_wasmd::tokenfactory::{Query, decode_query};
use cosmwasm_std::{Binary, ContractResult, SystemError, SystemResult};
use osmosis_state::TOKEN_FACTORY_VERSION;
use prost::Message as _;

use super::Host;
use crate::codec::DenomAuthorityMetadata;

const UNDEFINED: &str = "codespace: undefined, code: 1";
const ADDRESS_LENGTH: &str = "codespace: sdk, code: 9";

type Reply = Result<Vec<u8>, &'static str>;

impl Host<'_> {
    pub(super) fn custom_query(
        &mut self,
        raw: &[u8],
        vm_limit: u64,
    ) -> Result<SystemResult<ContractResult<Binary>>> {
        // wasmvm recognizes UnsupportedRequest as a system error. The
        // plugin's other errors become redacted, catchable contract replies.
        // Store failures and gas exhaustion must still unwind the host call.
        let reply = match decode_query(TOKEN_FACTORY_VERSION, raw) {
            Ok(Some(Query::FullDenom {
                creator_addr,
                subdenom,
            })) => full_denom(&creator_addr, &subdenom),
            Ok(Some(Query::Admin(denom))) => self.admin_response(&denom, vm_limit)?,
            Err(Fail::Error(_)) => Err(UNDEFINED),
            Err(Fail::Panic(text)) => bail!("token factory query panic: {text}"),
            // The standalone SDK module's other queries are absent in v33.
            Ok(_) => {
                let kind = "unknown osmosis query variant";
                self.charge(kind.len())?;
                return Ok(SystemResult::Err(SystemError::UnsupportedRequest {
                    kind: kind.to_owned(),
                }));
            }
        };
        Ok(SystemResult::Ok(match reply {
            Ok(data) => {
                self.charge(data.len())?;
                ContractResult::Ok(Binary::from(data))
            }
            Err(error) => {
                self.charge(error.len())?;
                ContractResult::Err(error.to_owned())
            }
        }))
    }

    fn admin_response(&mut self, denom: &str, vm_limit: u64) -> Result<Reply> {
        self.metered_query(vm_limit, |host, bill| {
            let key = keys::authority_key(denom);
            let raw = GasConfig::kv().read(key.len(), || host.base.get(keys::STORE, &key), bill)?;
            // The Go keeper unmarshals nil as the zero-value metadata.
            let bytes = raw.as_deref().unwrap_or_default();
            let Ok(metadata) = DenomAuthorityMetadata::decode(bytes) else {
                return Ok(Err(UNDEFINED));
            };
            Ok(Ok(response(br#"{"admin":"#, &metadata.admin)))
        })
    }
}

fn full_denom(creator: &str, subdenom: &str) -> Reply {
    // Validate without normalizing. The plugin uses the original address
    // string to construct the denomination, even for uppercase Bech32.
    match bech32::Codec::Sdk("osmo").decode(creator.as_bytes()) {
        Ok(address) if matches!(address.len(), 20 | 32) => {}
        Ok(_) | Err(bech32::Error::Empty | bech32::Error::TooLong(_)) => {
            return Err(ADDRESS_LENGTH);
        }
        Err(_) => return Err(UNDEFINED),
    }
    let rules = DenomRules::for_sdk(crate::SDK_VERSION);
    let denom = tokenfactory::create(rules, creator, subdenom).map_err(|e| match e {
        tokenfactory::Error::SubdenomTooLong => "codespace: tokenfactory, code: 8",
        tokenfactory::Error::CreatorTooLong => "codespace: tokenfactory, code: 9",
        tokenfactory::Error::InvalidCreator => "codespace: tokenfactory, code: 5",
        tokenfactory::Error::InvalidDenom(_) => UNDEFINED,
    })?;
    Ok(response(br#"{"denom":"#, denom.as_bytes()))
}

fn response(field: &[u8], value: &[u8]) -> Vec<u8> {
    let mut out = field.to_vec();
    cosmos_sdk_json::encode_string(&mut out, value);
    out.push(b'}');
    out
}
