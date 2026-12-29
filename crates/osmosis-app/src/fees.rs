//! Osmosis v33 pool manager taker fees (`x/poolmanager/taker_fee.go`).
//!
//! The caller chooses the effective rate, including any exemption. All
//! amounts use the input token's smallest unit. No balances are changed.

use anyhow::{Context as _, Result, ensure};
pub use cosmos_sdk_math::{Int, LegacyDec};
use cosmos_sdk_types::{DenomError, DenomRules};
use prost::Message as _;

use crate::Store;

const DENOMS: DenomRules = DenomRules::for_sdk(crate::SDK_VERSION);

fn validate_rate(rate: &LegacyDec) -> Result<()> {
    ensure!(!rate.is_negative(), "taker fee rate must be nonnegative");
    ensure!(rate <= &LegacyDec::one(), "taker fee rate exceeds one");
    Ok(())
}

fn pair_rate(value: &[u8]) -> Result<LegacyDec> {
    // sdk.DecProto is wire-compatible with BytesValue. Its field 1 is the
    // scaled integer in ASCII. One is 19 digits plus a tag and length.
    ensure!(value.len() <= 21, "oversized pair fee");
    let scaled = Vec::<u8>::decode(value).context("invalid pair fee protobuf")?;
    ensure!(!scaled.is_empty(), "missing pair fee");
    let rate = LegacyDec::unmarshal(&scaled)?;
    ensure!(scaled == rate.marshal(), "noncanonical pair fee");
    Ok(rate)
}

pub(crate) fn validate_denom(denom: &str) -> Result<()> {
    validate_next("", denom)
}

pub(crate) fn validate_next(previous: &str, denom: &str) -> Result<()> {
    DENOMS
        .validate_next(previous, denom)
        .map_err(|error| match error {
            DenomError::Length => anyhow::anyhow!("invalid denom length"),
            DenomError::Syntax => anyhow::anyhow!("invalid denom"),
            DenomError::Duplicate | DenomError::Unsorted => {
                anyhow::anyhow!("duplicate or unordered denomination")
            }
        })
}

/// Read the effective rate for an ordered pair, before sender exemptions.
///
/// Only absence of a pair override selects the default. A failed proof, a
/// missing default, or malformed state returns an error.
pub fn trading_pair_fee(store: &impl Store, token_in: &str, token_out: &str) -> Result<LegacyDec> {
    QuoteFees::Charge.rate(store, token_in, token_out)
}

#[derive(Clone, Copy)]
pub(crate) enum QuoteFees {
    Charge,
    // The v33 protocol module estimates trades without taker fees.
    // Execution must independently check its address against the whitelist.
    Protocol,
    // Distribution thresholds use CalcOutAmtGivenIn with a zero spread.
    IncentiveProbe,
}

impl QuoteFees {
    pub(crate) fn spread(self, configured: &str) -> &str {
        match self {
            Self::IncentiveProbe => "0",
            Self::Charge | Self::Protocol => configured,
        }
    }

    pub(crate) fn rate(
        self,
        store: &impl Store,
        token_in: &str,
        token_out: &str,
    ) -> Result<LegacyDec> {
        validate_denom(token_in)?;
        validate_denom(token_out)?;
        ensure!(token_in != token_out, "denominations must differ");
        match self {
            Self::Charge => stored_rate(store, token_in, token_out),
            Self::Protocol | Self::IncentiveProbe => Ok(LegacyDec::zero()),
        }
    }
}

fn stored_rate(store: &impl Store, token_in: &str, token_out: &str) -> Result<LegacyDec> {
    let key = format!("\x04|{token_in}|{token_out}");
    let rate = match store.get("poolmanager", key.as_bytes())? {
        Some(value) => pair_rate(&value)?,
        None => {
            let value = store
                .get("params", b"poolmanager/DefaultTakerFee")?
                .context("missing default taker fee")?;
            // Two quotes, one whole digit, a decimal point and 18 places.
            ensure!(value.len() <= 22, "oversized default fee");
            LegacyDec::from_json(&value).context("invalid default taker fee")?
        }
    };
    validate_rate(&rate)?;
    Ok(rate)
}

/// A fee split in one input-token denomination.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Quote {
    /// Total paid by the sender.
    pub gross: Int,
    /// Amount available to the pool.
    pub net: Int,
    /// Amount paid to the taker fee collector.
    pub fee: Int,
}

fn factor(amount: &Int, rate: &LegacyDec) -> Result<LegacyDec> {
    ensure!(!amount.is_negative(), "input amount must be nonnegative");
    validate_rate(rate)?;
    Ok(LegacyDec::one().checked_sub(rate)?)
}

/// `CalcTakerFeeExactIn` rounds the pool's share down to whole units.
/// The collector receives the remainder, even for a one-unit payment.
pub fn exact_in(gross: &Int, rate: &LegacyDec) -> Result<Quote> {
    let net = factor(gross, rate)?.checked_mul_int(gross)?.truncate_int();
    Ok(Quote {
        gross: gross.clone(),
        fee: gross.checked_sub(&net)?,
        net,
    })
}

/// `CalcTakerFeeExactOut` returns what the sender must pay when the pool
/// needs `net` input units. A 100% rate leaves no input for the pool.
pub fn exact_out(net: &Int, rate: &LegacyDec) -> Result<Quote> {
    let retained = factor(net, rate)?;
    ensure!(!retained.is_zero(), "exact-out requires a rate below one");
    // Go applies LegacyDec.Quo's 18-place rounding before Ceil.
    let gross = net
        .to_legacy_dec()
        .checked_quo(&retained)?
        .ceil()?
        .truncate_int();
    Ok(Quote {
        fee: gross.checked_sub(net)?,
        gross,
        net: net.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rates;

    impl Store for Rates {
        fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
            match (store, key) {
                ("poolmanager", b"\x04|uosmo|uion") => {
                    Ok(Some(b"\x0a\x105000000000000000".to_vec()))
                }
                ("poolmanager", b"\x04|uion|uosmo") => Ok(None),
                ("poolmanager", b"\x04|uosmo|uatom") => anyhow::bail!("invalid proof"),
                ("params", b"poolmanager/DefaultTakerFee") => {
                    Ok(Some(br#""0.001000000000000000""#.to_vec()))
                }
                _ => anyhow::bail!("unexpected store read"),
            }
        }
    }

    // An override is directional. Only the missing reverse pair uses params.
    #[test]
    fn denominations_follow_the_osmosis_go_toolchain() -> Result<()> {
        validate_denom("aé")?;
        validate_denom("utoken٩")?;
        assert!(validate_denom("éosmo").is_err());
        // U+1C89 became a letter in Unicode 16. Go 1.26 uses 15.0.
        assert!(validate_denom("u\u{1c89}").is_err());
        assert!(validate_next("uosmo", "uosmo").is_err());
        assert!(validate_next("uosmo", "uatom").is_err());
        Ok(())
    }

    #[test]
    fn ordered_pair_and_default_rates() -> Result<()> {
        let direct = trading_pair_fee(&Rates, "uosmo", "uion")?;
        let reverse = trading_pair_fee(&Rates, "uion", "uosmo")?;
        assert_eq!(direct, "0.005".parse()?);
        assert_eq!(reverse, "0.001".parse()?);
        Ok(())
    }

    // A proof error may never be converted to absence and a default fee.
    #[test]
    fn failed_proof_prevents_default_lookup() {
        let result = trading_pair_fee(&Rates, "uosmo", "uatom");
        assert!(result.is_err_and(|err| err.to_string() == "invalid proof"));
    }

    // Distinguish a stored zero fee from an omitted or oversized field.
    #[test]
    fn pair_fee_encoding_bounds() -> Result<()> {
        assert_eq!(pair_rate(b"\x0a\x010")?, LegacyDec::zero());
        assert!(pair_rate(&[]).is_err());
        assert!(pair_rate(&[0; 22]).is_err());
        Ok(())
    }

    // Non-exempt cases in Osmosis v33's x/poolmanager/taker_fee_test.go,
    // TestChargeTakerFee. Both swap directions start from 10,000,000 units.
    #[test]
    fn go_charge_taker_fee() -> Result<()> {
        let amount = Int::from_u64(10_000_000);
        let rate = "0.01".parse()?;
        let input = exact_in(&amount, &rate)?;
        assert_eq!(input.gross, amount);
        assert_eq!(input.net, Int::from_u64(9_900_000));
        assert_eq!(input.fee, Int::from_u64(100_000));
        let output = exact_out(&amount, &rate)?;
        assert_eq!(output.net, amount);
        assert_eq!(output.gross, Int::from_u64(10_101_011));
        assert_eq!(output.fee, Int::from_u64(101_011));
        Ok(())
    }

    // Keep all 18 digits, including when a one-unit change crosses a boundary.
    #[test]
    fn smallest_rate_rounds_in_favor_of_the_collector() -> Result<()> {
        let rate = LegacyDec::smallest();
        let amount = Int::from_u64(1_000_000_000_000_000_001);
        let quote = exact_in(&amount, &rate)?;
        assert_eq!(quote.fee, Int::from_u64(2));
        assert_eq!(quote.net, Int::from_u64(999_999_999_999_999_999));
        let one = exact_in(&Int::one(), &rate)?;
        assert_eq!(one.net, Int::zero());
        assert_eq!(exact_out(&Int::one(), &rate)?.gross, Int::from_u64(2));
        Ok(())
    }

    // Zero preserves the amount. Only exact-in can consume the entire input.
    #[test]
    fn rate_endpoints() -> Result<()> {
        let amount = Int::from_u64(7);
        let free = exact_in(&amount, &LegacyDec::zero())?;
        assert_eq!(free.net, amount);
        assert_eq!(free.fee, Int::zero());
        assert_eq!(free, exact_out(&amount, &LegacyDec::zero())?);
        let all = exact_in(&amount, &LegacyDec::one())?;
        assert_eq!(all.fee, amount);
        assert_eq!(all.net, Int::zero());
        assert!(exact_out(&amount, &LegacyDec::one()).is_err());
        Ok(())
    }

    // Invalid inputs and a quotient larger than an SDK Int return errors.
    #[test]
    fn invalid_inputs_and_overflow() {
        for quote in [exact_in, exact_out] {
            assert!(quote(&Int::from_i64(-1), &LegacyDec::zero()).is_err());
            assert!(quote(&Int::one(), &LegacyDec::smallest().neg()).is_err());
            assert!(quote(&Int::one(), &LegacyDec::new(2)).is_err());
        }
        let max = LegacyDec::max_value().truncate_int();
        assert!(exact_out(&max, &LegacyDec::smallest()).is_err());
    }
}
