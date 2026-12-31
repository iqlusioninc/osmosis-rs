//! The signed transaction result authenticates gas consumption separately
//! from the state root. Neither result is supplied to message execution.

use super::*;
use crate::replay::recorded::{Recording, check_balances, send_policy};
use cosmos_sdk_store::{auth, staking as keys};
use osmosis_verify::chain::{Config, Follower, Time};
use osmosis_verify::state::State;

fn check(
    fixture: &str,
    bank: Option<&str>,
    height: i64,
    hash: &str,
    code: u32,
    used: i64,
) -> Result<()> {
    let rpc = Recording(serde_json::from_str(fixture)?);
    let mut follower = Follower::new(&rpc, height, &hex::decode(hash)?, Config::default())?;
    let now = Time::from_unix(1_798_412_400, 0);
    let block = follower.advance(&rpc, now)?;
    let next = follower.advance(&rpc, now)?;
    let parent = State::new(&rpc, &block);
    let mut ante = Changes::default();
    let admitted = tx::authenticate_at(
        &parent,
        block.block(),
        0,
        &mut ante,
        #[cfg(feature = "wasm-runtime")]
        None,
    )?;
    let bank_send = admitted.tx.messages[0].type_url == send::MSG_SEND;
    assert_eq!(bank.is_some(), bank_send);
    let policy = match bank {
        Some(witness) => send_policy(&rpc, &block, witness, &["uosmo"])?,
        None => Changes::default(),
    };
    let parent = policy.overlay(&parent);
    let delivery = run_admitted(
        &ante.overlay(&parent),
        &mut crate::replay::BlockContext::new(&block.block().header),
        &admitted,
        &[],
        #[cfg(feature = "wasm-runtime")]
        None,
        #[cfg(feature = "wasm-runtime")]
        0,
    )?;
    assert_eq!(delivery.receipt.code, code);
    let candidate = Transition {
        changes: delivery.changes,
        receipts: vec![delivery.receipt],
    };
    candidate.check_results(next.previous_results())?;
    assert_eq!(candidate.metered_txs(), 1);
    let mut wrong = next.previous_results().to_vec();
    assert_eq!(wrong[0].gas_used, used);
    wrong[0].gas_used -= 1;
    assert!(candidate.check_results(&wrong).is_err());
    if admitted.tx.messages[0].type_url == rewards::withdraw::WITHDRAW {
        let after = State::new(&rpc, &next);
        let account = auth::account_key(&admitted.tx.address);
        assert_eq!(
            ante.get(&parent, "acc", &account)?,
            after.get("acc", &account)?
        );
        if code == 11 {
            assert_eq!(candidate.changes.iter().count(), 0);
            check_balances(&after, &ante, 2)?;
            // The fee pool write exceeds the gas budget. Neither its
            // update nor the preceding payout may reach committed state.
            assert_eq!(
                parent.get("distribution", &[0])?,
                after.get("distribution", &[0])?
            );
            let distribution = balances::module("distribution");
            let key = cosmos_sdk_store::bank::balance_key(
                &cosmos_sdk_store::length_prefixed(&distribution)?,
                b"uosmo",
            );
            assert_eq!(parent.get("bank", &key)?, after.get("bank", &key)?);
        } else {
            let mut count = 0;
            for (name, key, value) in candidate
                .changes
                .iter()
                .filter(|(s, _, _)| *s == "distribution")
            {
                assert_eq!(after.get(name, key)?.as_deref(), value);
                count += 1;
            }
            assert!(count >= 6);
            ante.extend(candidate.changes);
            check_balances(&after, &ante, 3)?;
        }
        return Ok(());
    }
    if code == 11 {
        assert_eq!(candidate.changes.iter().count(), 0);
        let after = State::new(&rpc, &next);
        check_balances(&after, &ante, 2)?;
        let account = auth::account_key(&admitted.tx.address);
        assert_eq!(
            ante.get(&parent, "acc", &account)?,
            after.get("acc", &account)?
        );
        let msg: celestia_proto::cosmos::staking::v1beta1::MsgDelegate =
            decode(&admitted.tx.messages[0].value)?;
        let op = cosmos_sdk_store::length_prefixed(&staking::operator(&msg.validator_address)?)?;
        let owner = cosmos_sdk_store::length_prefixed(&admitted.tx.address)?;
        for key in [
            cosmos_sdk_store::address_key(keys::VALIDATORS, &op),
            keys::delegation(&owner, &op),
        ] {
            assert_eq!(parent.get("staking", &key)?, after.get("staking", &key)?);
        }
    } else if bank_send {
        let balances = candidate
            .changes
            .iter()
            .filter(|(s, k, _)| *s == "bank" && k[0] == cosmos_sdk_store::bank::BALANCES);
        assert_eq!(balances.count(), 2);
    } else {
        assert!(
            candidate
                .changes
                .iter()
                .any(|(s, k, _)| s == "staking" && k[0] == keys::DELEGATION)
        );
    }
    Ok(())
}

#[test]
fn delegation_gas_with_a_nonempty_memo() -> Result<()> {
    check(
        include_str!("../../../osmosis-verify/tests/fixtures/delegate-gas-79260111.json"),
        None,
        79_260_111,
        "D220F54EE43AE4AFA8F81056B44EFA896635990E35A4B99A8AE83E6126554738",
        0,
        330_944,
    )
}

#[test]
fn delegation_gas_with_direct_signing() -> Result<()> {
    check(
        include_str!("../../../osmosis-verify/tests/fixtures/delegate-gas-79261348.json"),
        None,
        79_261_348,
        "3D0EF38DB0E0CD52D167A3272792D368F496D9C38B7886ADAFB58BDBA0F6F4D8",
        0,
        332_674,
    )
}

#[test]
fn delegation_gas_with_a_reward_transfer() -> Result<()> {
    check(
        include_str!("../../../osmosis-verify/tests/fixtures/delegate-gas-79262160.json"),
        None,
        79_262_160,
        "639C4FA3BD4F124851A57254EF767CBEE72BAFCC2E172DBB5F3725A07D1F5E69",
        0,
        386_413,
    )
}

#[test]
fn delegation_gas_stops_on_the_first_write_past_the_limit() -> Result<()> {
    check(
        include_str!("../../../osmosis-verify/tests/fixtures/delegate-gas-79262319.json"),
        None,
        79_262_319,
        "D9F6F38CEE8B697BA44110029235042421742BF1D95E6C69BE289D7665032746",
        11,
        300_272,
    )
}

struct WithSlash<S> {
    state: S,
    event: osmosis_state::Leaf,
}

impl<S: Store> Store for WithSlash<S> {
    fn get(&self, name: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
        self.state.get(name, key)
    }
}

impl<S: OrderedStore> OrderedStore for WithSlash<S> {
    fn neighbors(&self, name: &str, key: &[u8]) -> Result<osmosis_state::Neighbors> {
        ensure!(name == "distribution", "unexpected iterator");
        let row = || osmosis_state::Leaf {
            key: self.event.key.clone(),
            value: self.event.value.clone(),
        };
        let first = key < self.event.key.as_slice();
        Ok(osmosis_state::Neighbors {
            left: (!first).then(row),
            right: first.then(row),
        })
    }
}

// Compare both alternative staking hooks against the v33 Go handler on
// the same synthetic changes to a recorded parent.
#[test]
fn delegation_gas_for_new_stake_and_a_slash_in_the_starting_period() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../osmosis-verify/tests/fixtures/delegate-gas-79262160.json"
    ))?);
    let anchor = hex::decode("639C4FA3BD4F124851A57254EF767CBEE72BAFCC2E172DBB5F3725A07D1F5E69")?;
    let mut follower = Follower::new(&rpc, 79_262_160, &anchor, Config::default())?;
    let block = follower.advance(&rpc, Time::from_unix(1_798_387_200, 0))?;
    let parent = State::new(&rpc, &block);
    let mut ante = Changes::default();
    let admitted = tx::authenticate_at(
        &parent,
        block.block(),
        0,
        &mut ante,
        #[cfg(feature = "wasm-runtime")]
        None,
    )?;
    let msg: celestia_proto::cosmos::staking::v1beta1::MsgDelegate =
        decode(&admitted.tx.messages[0].value)?;
    let op = cosmos_sdk_store::length_prefixed(&staking::operator(&msg.validator_address)?)?;
    // This event has no effect on stake but the iterator charges it
    // at creation and then again on Next.
    let event = osmosis_state::Leaf {
        key: cosmos_sdk_store::distribution::slash_event(&op, 79_261_816, 1_860_175),
        value: celestia_proto::cosmos::distribution::v1beta1::ValidatorSlashEvent {
            validator_period: 1_860_175,
            fraction: "500000000000000000".into(),
        }
        .encode_to_vec(),
    };
    let delivery = run_admitted(
        &WithSlash {
            state: ante.overlay(&parent),
            event,
        },
        &mut crate::replay::BlockContext::new(&block.block().header),
        &admitted,
        &[],
        #[cfg(feature = "wasm-runtime")]
        None,
        #[cfg(feature = "wasm-runtime")]
        0,
    )?;
    assert_eq!(delivery.receipt.code, 0);
    assert_eq!(delivery.receipt.gas_used, Some(386_815));
    let owner = cosmos_sdk_store::length_prefixed(&admitted.tx.address)?;
    ante.remove("staking", keys::delegation(&owner, &op));
    ante.remove(
        "distribution",
        cosmos_sdk_store::distribution::starting_info(&op, &owner),
    );
    let fresh = run_admitted(
        &ante.overlay(&parent),
        &mut crate::replay::BlockContext::new(&block.block().header),
        &admitted,
        &[],
        #[cfg(feature = "wasm-runtime")]
        None,
        #[cfg(feature = "wasm-runtime")]
        0,
    )?;
    assert_eq!(fresh.receipt.code, 0);
    assert_eq!(fresh.receipt.gas_used, Some(195_685));
    Ok(())
}

#[test]
fn native_send_gas_creates_a_recipient() -> Result<()> {
    check(
        include_str!("../../../osmosis-verify/tests/fixtures/send-gas-79260316.json"),
        Some(include_str!(
            "../../../osmosis-verify/tests/fixtures/bank-79260316.json"
        )),
        79_260_316,
        "7411BF61B800EC88BFE3C2CC936B63A5E78F5E104E15A6C333DC1241673229E5",
        0,
        104_250,
    )
}

#[test]
fn native_send_gas_sets_a_key_and_empties_the_balance() -> Result<()> {
    check(
        include_str!("../../../osmosis-verify/tests/fixtures/send-gas-79260331.json"),
        Some(include_str!(
            "../../../osmosis-verify/tests/fixtures/bank-79260331.json"
        )),
        79_260_331,
        "19B895D288746409868A0C3C40DF3E9975CC33EF5D282B46C263723ABE9B1D8F",
        0,
        99_533,
    )
}

#[test]
fn native_send_gas_credits_an_existing_recipient() -> Result<()> {
    check(
        include_str!("../../../osmosis-verify/tests/fixtures/send-gas-79260502.json"),
        Some(include_str!(
            "../../../osmosis-verify/tests/fixtures/bank-79260502.json"
        )),
        79_260_502,
        "0C9E51E21548FE9DC373ABE7C27A1D241F7C873814DA3EB2E416ECAABD483E6E",
        0,
        90_555,
    )
}

// Change the target status and jail flag in the recorded delegation.
// The Go handler uses the not-bonded pool for all three cases but
// writes the power index only for validators outside jail.
#[test]
fn delegation_gas_with_a_jailed_validator() -> Result<()> {
    use celestia_proto::cosmos::staking::v1beta1::BondStatus;
    check_inactive_delegation(BondStatus::Unbonded, true, 382_982)
}

#[test]
fn delegation_gas_with_unjailed_standby_validators() -> Result<()> {
    use celestia_proto::cosmos::staking::v1beta1::BondStatus;
    for status in [BondStatus::Unbonded, BondStatus::Unbonding] {
        check_inactive_delegation(status, false, 386_404)?;
    }
    Ok(())
}

fn check_inactive_delegation(
    status: celestia_proto::cosmos::staking::v1beta1::BondStatus,
    jailed: bool,
    expected_gas: i64,
) -> Result<()> {
    use celestia_proto::cosmos::staking::v1beta1::{MsgDelegate, Validator};
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../osmosis-verify/tests/fixtures/delegate-gas-79262160.json"
    ))?);
    let anchor = hex::decode("639C4FA3BD4F124851A57254EF767CBEE72BAFCC2E172DBB5F3725A07D1F5E69")?;
    let mut follower = Follower::new(&rpc, 79_262_160, &anchor, Config::default())?;
    let block = follower.advance(&rpc, Time::from_unix(1_798_387_200, 0))?;
    let parent = State::new(&rpc, &block);
    let mut input = Changes::default();
    let admitted = tx::authenticate_at(
        &parent,
        block.block(),
        0,
        &mut input,
        #[cfg(feature = "wasm-runtime")]
        None,
    )?;
    let msg: MsgDelegate = decode(&admitted.tx.messages[0].value)?;
    let op = cosmos_sdk_store::length_prefixed(&staking::operator(&msg.validator_address)?)?;
    let key = cosmos_sdk_store::address_key(keys::VALIDATORS, &op);
    let mut target: Validator = decode(&read(&parent, "staking", &key)?)?;
    target.status = status as i32;
    target.jailed = jailed;
    input.set("staking", key, target.encode_to_vec());
    let delivery = run_admitted(
        &input.overlay(&parent),
        &mut crate::replay::BlockContext::new(&block.block().header),
        &admitted,
        &[],
        #[cfg(feature = "wasm-runtime")]
        None,
        #[cfg(feature = "wasm-runtime")]
        0,
    )?;
    assert_eq!(delivery.receipt.code, 0);
    assert_eq!(delivery.receipt.gas_used, Some(expected_gas));
    let value = amount(msg.amount.context("missing deposit")?.amount.as_bytes())?;
    for (pool, credited) in [
        ("bonded_tokens_pool", false),
        ("not_bonded_tokens_pool", true),
    ] {
        let mut key = balances::prefix(&balances::module(pool))?;
        key.extend_from_slice(b"uosmo");
        let prior = balances::stored_amount(&read(&parent, "bank", &key)?)?;
        let after = delivery.changes.overlay(&parent);
        let actual = balances::stored_amount(&read(&after, "bank", &key)?)?;
        let expected = if credited {
            prior.checked_add(&value)?
        } else {
            prior
        };
        assert_eq!(actual, expected);
    }
    Ok(())
}

#[test]
fn withdrawal_stops_at_the_community_pool_write() -> Result<()> {
    check(
        include_str!("../../../osmosis-verify/tests/fixtures/withdraw-gas-79278006.json"),
        None,
        79_278_006,
        "E7B182CB8934687BA13CFC8E1A9A7FD1436BEBAB2DA84891F3855DD0ADCCCB51",
        11,
        254_542,
    )
}

#[test]
fn withdrawal_pays_and_reinitializes_the_delegation() -> Result<()> {
    check(
        include_str!("../../../osmosis-verify/tests/fixtures/withdraw-gas-79277050.json"),
        None,
        79_277_050,
        "45C56BA32C4C8579C5AD7B0DECB00CCAD6293DC85DA890D9EBFBFB0960F00BE0",
        0,
        274_646,
    )
}

#[test]
fn withdrawal_batch_rolls_back_earlier_payouts_on_gas_exhaustion() -> Result<()> {
    check(
        include_str!("../../../osmosis-verify/tests/fixtures/withdraw-gas-79290705.json"),
        None,
        79_290_705,
        "F7BFA093AC73C60CEDAA67995BA3647CF6634533E8CB2818241734C5EF7C520A",
        11,
        764_725,
    )
}

#[test]
fn withdrawal_batch_reuses_the_meter_and_intermediate_balances() -> Result<()> {
    check(
        include_str!("../../../osmosis-verify/tests/fixtures/withdraw-gas-79290822.json"),
        None,
        79_290_822,
        "4056DAAB3D9E17653393829C0D8427BB69E8435D1191F5806681AC6358E9287A",
        0,
        535_586,
    )
}
