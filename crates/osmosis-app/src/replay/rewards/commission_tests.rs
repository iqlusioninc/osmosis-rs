//! The second transaction pays self-delegation rewards and then commission
//! to the validator's configured withdrawal address.

use super::*;
use crate::replay::recorded::{Recording, check_balances};
use crate::replay::{Transition, run_messages, tx};
use ctypes::Time;
use osmosis_verify::chain::{Config, Follower};
use osmosis_verify::state::State;

#[test]
fn signed_commission_follows_delegator_rewards() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../osmosis-verify/tests/fixtures/commission-79241362.json"
    ))?);
    let hash = hex::decode("75BFCCF20C07E7FD13235E786182DFC514D90875C3D07AD10EA6F7073C73591D")?;
    let mut chain = Follower::for_replay(&rpc, 79_241_362, &hash, Config::default())?;
    let now = Time::from_unix(1_798_368_366, 0);
    let verified = chain.advance(&rpc, now)?;
    let next = chain.advance(&rpc, now)?;
    let block = verified.block();
    let before = State::new(&rpc, &verified);
    let after = State::new(&rpc, &next);
    let mut ante = Changes::default();
    let signed = tx::authenticate(&before, &block.header, &block.data.txs[1].0, 2, &mut ante)?;
    assert_eq!(signed.messages.len(), 2);
    assert_eq!(signed.messages[0].type_url, withdraw::WITHDRAW);
    assert_eq!(signed.messages[1].type_url, withdraw::COMMISSION);
    let parent = ante.overlay(&before);
    let delivered = run_messages(
        &parent,
        &block.header,
        &signed,
        #[cfg(feature = "wasm-runtime")]
        None,
        #[cfg(feature = "wasm-runtime")]
        1,
    )?;
    let transition = Transition {
        receipts: vec![delivered.receipt],
        changes: delivered.changes,
    };
    transition.check_results(&next.previous_results()[1..2])?;
    check_balances(&after, &transition.changes, 2)?;
    for (store, key, value) in transition
        .changes
        .iter()
        .filter(|(store, _, _)| *store == STORE)
    {
        assert_eq!(
            value,
            after.get(store, key)?.as_deref(),
            "distribution/{}",
            hex::encode(key)
        );
    }
    let key = address_key(
        keys::ACCUMULATED_COMMISSION,
        &length_prefixed(&signed.address)?,
    );
    let current = transition.changes.overlay(&parent);
    let commission: ValidatorAccumulatedCommission =
        decode(&crate::replay::read(&current, STORE, &key)?)?;
    assert_eq!(commission.commission.len(), 1);
    assert_eq!(commission.commission[0].amount, "908758115611160220");

    // A second withdrawal has only fractional commission. It does not
    // touch a balance or return a zero coin like a delegator reward.
    let mut fraction_only = Changes::default();
    let response = withdraw::commission(
        &current,
        &signed,
        &signed.messages[1].value,
        &mut fraction_only,
    )?;
    assert!(response.is_empty());
    assert_eq!(fraction_only.iter().count(), 2);
    for (name, k, v) in fraction_only.iter() {
        assert_eq!(name, STORE);
        assert_eq!(v, current.get(name, k)?.as_deref());
    }

    let recipient = crate::replay::read(
        &parent,
        STORE,
        &address_key(keys::WITHDRAW_ADDR, &length_prefixed(&signed.address)?),
    )?;
    let mut missing = Changes::default();
    missing.remove("acc", cosmos_sdk_store::auth::account_key(&recipient));
    let mut rejected = Changes::default();
    assert!(
        withdraw::commission(
            &missing.overlay(&parent),
            &signed,
            &signed.messages[1].value,
            &mut rejected
        )
        .is_err()
    );
    assert_eq!(rejected.iter().count(), 0);
    let mut wrong_signer = signed;
    wrong_signer.address[0] ^= 1;
    let error = withdraw::commission(
        &parent,
        &wrong_signer,
        &wrong_signer.messages[1].value,
        &mut rejected,
    );
    assert!(error.is_err_and(|e| e.to_string().contains("commission signer mismatch")));
    assert_eq!(rejected.iter().count(), 0);
    Ok(())
}
