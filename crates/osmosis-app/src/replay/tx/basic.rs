//! Stateless fee and signer checks for the single-signer replay subset.

use super::Fee;
use anyhow::Result;

impl Fee {
    // Replay accepts one message signer and verifies its authority in
    // each message handler. An explicit payer may spell the same address
    // differently. It must never add a second required signature.
    fn signer_count(&self, signer: &[u8]) -> Result<usize> {
        use bech32::{ToBase32 as _, Variant};
        use cosmos_sdk_types::address::bech32::Codec;

        if self.payer.is_empty() {
            return Ok(1);
        }
        let required = cosmos_sdk_signing::transaction_signers(
            crate::SDK_VERSION,
            [Ok::<_, anyhow::Error>(vec![signer.to_vec()])],
            &self.payer,
            |address| {
                Ok(bech32::encode(
                    "osmo",
                    address.to_base32(),
                    Variant::Bech32,
                )?)
            },
            |payer| Ok(Codec::Auth("osmo").decode(payer.as_bytes())?),
        )?;
        Ok(required.len())
    }

    pub(super) fn validate(&self, signer: &[u8], signatures: usize) -> Result<()> {
        use cosmos_sdk_types::address::bech32::Codec;
        use cosmos_sdk_types::tx::{self, BasicError, FeeAmount};

        // The replay subset admits canonical positive fee coins. The
        // payment step still validates the complete decimal and fee route.
        let amounts = self.amount.iter().map(|coin| {
            Ok(match coin.amount.first() {
                None => FeeAmount::Nil,
                Some(b'-') => FeeAmount::Negative,
                Some(_) => FeeAmount::Nonnegative,
            })
        });
        let fee = tx::Fee {
            gas_limit: self.gas_limit,
            amounts,
            payer: &self.payer,
        };
        tx::validate_basic(
            Some(fee),
            signatures,
            |text| {
                Codec::Sdk("osmo").decode(text.as_bytes())?;
                Ok(())
            },
            || self.signer_count(signer),
        )
        .map_err(|error| match error {
            BasicError::InvalidPayer(e) | BasicError::Decode(e) => e,
            BasicError::WrongCount {
                expected: 2,
                actual: 1,
            } => anyhow::anyhow!("separate fee payer unsupported"),
            BasicError::WrongCount { expected, actual } => {
                anyhow::anyhow!("expected {expected} signatures, got {actual}")
            }
            BasicError::NoSignatures => anyhow::anyhow!("missing signature"),
            BasicError::InvalidGas(limit) => {
                anyhow::anyhow!("gas limit {limit} exceeds the SDK maximum")
            }
            BasicError::NegativeAmount => anyhow::anyhow!("negative fee amount"),
            BasicError::NilAmount => anyhow::anyhow!("missing fee amount"),
            BasicError::MissingFee => anyhow::anyhow!("missing fee"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::Coin;
    use anyhow::Context as _;
    #[test]
    fn basic_fee_checks_precede_signer_resolution() -> Result<()> {
        use cosmos_sdk_types::tx::MAX_GAS_WANTED;
        let coin = |amount: &[u8]| Coin {
            denom: "uosmo".into(),
            amount: amount.to_vec(),
        };
        let mut fee = Fee {
            gas_limit: MAX_GAS_WANTED + 1,
            payer: "invalid".into(),
            amount: vec![coin(b"-1"), coin(b"")],
        };
        let signer = [7; 20];
        let failed = |fee: &Fee| -> Result<String> {
            Ok(fee
                .validate(&signer, 1)
                .err()
                .context("accepted invalid fee")?
                .to_string())
        };
        assert!(failed(&fee)?.contains("exceeds the SDK maximum"));
        fee.gas_limit = MAX_GAS_WANTED;
        assert!(failed(&fee)?.contains("missing fee amount"));
        fee.amount.pop();
        assert!(failed(&fee)?.contains("negative fee amount"));
        fee.amount.clear();
        assert!(fee.validate(&signer, 1).is_err());
        fee.payer.clear();
        assert!(fee.validate(&signer, 0).is_err());
        assert!(fee.validate(&signer, 2).is_err());
        fee.validate(&signer, 1)
    }

    #[test]
    fn single_signer_must_pay_its_own_fee() -> Result<()> {
        use bech32::{ToBase32 as _, Variant};
        let encode = |prefix, id: u8| bech32::encode(prefix, [id; 20].to_base32(), Variant::Bech32);
        let signer = encode("osmo", 7)?;
        let mut fee = Fee::default();
        fee.validate(&[7; 20], 1)?;
        fee.payer.clone_from(&signer);
        fee.validate(&[7; 20], 1)?;
        assert!(fee.validate(&[8; 20], 1).is_err());
        fee.payer = signer.to_ascii_uppercase();
        fee.validate(&[7; 20], 1)?;
        assert_eq!(fee.payer, signer.to_ascii_uppercase());
        for invalid in [
            encode("cosmos", 7)?,
            signer.replacen("osmo", "OSmo", 1),
            "osmo".into(),
        ] {
            fee.payer = invalid;
            assert!(fee.validate(&[7; 20], 1).is_err());
        }
        Ok(())
    }
}
