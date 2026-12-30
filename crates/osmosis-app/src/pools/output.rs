//! The v33 poolmanager plans exact-output routes from the last leg to
//! the first. Queries and swaps read the same state for every visit.
//! Only execution applies writes, in the opposite order.

use anyhow::{Context as _, Result, ensure};
use osmosis_state::OrderedStore;
use serde_json::{Value, json};

use super::{CosmWasmPool, Estimate, Hop, Kind, MAX_HOPS, protocol_type, quote};
use crate::codec::amount;
use crate::fees::{self, Int, LegacyDec};

pub(crate) enum Step {
    Native(Box<Estimate>),
    Contract(Box<ContractStep>),
}

impl Step {
    pub(crate) fn gross(&self) -> &Int {
        match self {
            Self::Contract(step) => &step.payment.gross,
            Self::Native(quote) => &quote.input().gross,
        }
    }
}

pub(crate) struct ContractStep {
    pub(crate) pool: CosmWasmPool,
    pub(crate) payment: fees::Quote,
    pub(crate) output: Int,
}

pub(crate) fn token(denom: &str, value: &Int) -> Value {
    json!({"denom":denom,"amount":value.to_string()})
}

fn required(result: &Value, denom: &str) -> Result<Int> {
    let input = &result["token_in"];
    ensure!(
        input["denom"] == denom,
        "contract quoted another denomination"
    );
    let value = amount(
        input["amount"]
            .as_str()
            .context("missing input amount")?
            .as_bytes(),
    )?;
    ensure!(value.is_positive(), "nonpositive swap input");
    Ok(value)
}

pub(crate) fn spread(fee: &[u8]) -> Result<LegacyDec> {
    #[derive(serde::Deserialize)]
    struct Response {
        swap_fee: String,
    }
    let response: Response = serde_json::from_slice(fee)?;
    Ok(LegacyDec::from_str_go(&response.swap_fee)?)
}

pub(crate) fn plan(
    store: &impl OrderedStore,
    initial: &str,
    hops: &[Hop],
    specified: &Int,
    mut smart: impl FnMut(&str, &[u8]) -> Result<Vec<u8>>,
) -> Result<Vec<Step>> {
    ensure!(
        (1..=MAX_HOPS).contains(&hops.len()),
        "invalid exact-output route length"
    );
    ensure!(specified.is_positive(), "expected positive output");
    let mut output = specified.clone();
    let mut steps = Vec::with_capacity(hops.len());
    for (index, hop) in hops.iter().enumerate().rev() {
        let input = if index == 0 {
            initial
        } else {
            &hops[index - 1].token_out
        };
        fees::validate_denom(input)?;
        fees::validate_denom(&hop.token_out)?;
        ensure!(input != hop.token_out, "same denomination swap");
        let id = hop.pool_id;
        ensure!(id != 0, "pool IDs start at one");
        let step = if protocol_type(store, id)? == 3 {
            let pool = CosmWasmPool::load(store, id)?;
            let fee = smart(&pool.address, br#"{"get_swap_fee":{}}"#)?;
            let rate = fees::trading_pair_fee(store, input, &hop.token_out)?;
            let request = serde_json::to_vec(&json!({
                "calc_in_amt_given_out":{
                    "token_in_denom":input,"token_out":token(&hop.token_out, &output),
                    "swap_fee":spread(&fee)?.to_string()
                }
            }))?;
            let result = smart(&pool.address, &request)?;
            let net = required(&serde_json::from_slice(&result)?, input)?;
            let payment = fees::exact_out(&net, &rate)?;
            Step::Contract(Box::new(ContractStep {
                pool,
                payment,
                output,
            }))
        } else {
            let estimate = quote(store, id, input, &hop.token_out, &output, Kind::ExactOut)?;
            Step::Native(Box::new(estimate))
        };
        output = step.gross().clone();
        steps.push(step);
    }
    steps.reverse();
    Ok(steps)
}
