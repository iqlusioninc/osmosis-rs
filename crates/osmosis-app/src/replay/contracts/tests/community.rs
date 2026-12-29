//! Replay the two boneOsmo debits from the funding contract against
//! the balance and distribution proofs on either side of the block.

use super::*;
use crate::replay::recorded::Recording;
use celestia_proto::cosmos::{
    base::v1beta1::Coin as BankCoin, distribution::v1beta1::MsgFundCommunityPool,
};
use cosmwasm_std::{DistributionMsg, SubMsg, SubMsgResult};
use osmosis_verify::chain::{Config, Follower};
use osmosis_verify::state::State;

const SIGNER: &str = "osmo166yrd7anjg3h7epjsjghlf2uu403phjflk4gygmlelykwlustwysxvgv4c";
const TOKEN: &str =
    "factory/osmo1s3l0lcqc7tu0vpj6wdjz9wqpxv8nk6eraevje4fuwkyjnwuy82qsx3lduv/boneOsmo";
const FUND: &str = "/cosmos.distribution.v1beta1.MsgFundCommunityPool";

fn envelope(who: &str, units: &str) -> CosmosMsg {
    let message = MsgFundCommunityPool {
        depositor: who.into(),
        amount: vec![BankCoin {
            denom: TOKEN.into(),
            amount: units.into(),
        }],
    };
    CosmosMsg::Any(AnyMsg {
        type_url: FUND.into(),
        value: message.encode_to_vec().into(),
    })
}

#[test]
fn community_pool_keeps_the_bank_balance_and_decimal_pool_in_sync() -> Result<()> {
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../../osmosis-verify/tests/fixtures/community-pool-79266404.json"
    ))?);
    let hash = hex::decode("88551FE708DC20B7762166EB84C7852C02C7D60B2E3DBD7BC047FD82D8EB9B57")?;
    let mut follower = Follower::for_replay(&rpc, 79_266_404, &hash, Config::default())?;
    let clock = ctypes::Time::from_unix(1_798_394_000, 0);
    let verified = follower.advance(&rpc, clock)?;
    let next = follower.advance(&rpc, clock)?;
    let store = State::new(&rpc, &verified);
    let after = State::new(&rpc, &next);
    let header = &verified.block().header;
    let dir = tempfile::tempdir()?;
    let mut vm = Runtime::new(dir.path(), header)?;
    let sender = balances::address(SIGNER)?;
    let distribution = balances::module("distribution");
    let mut touched = swaps::Activity::default();
    let mut failed = Changes::default();
    let mut dispatch = Dispatch::new(&store, &mut failed, &mut vm, 2, header, &mut touched);
    for invalid in [
        envelope(ADAPTER, "1"),
        envelope(SIGNER, "0"),
        envelope(SIGNER, "900000000000"),
    ] {
        assert!(
            dispatch
                .dispatch_child(SIGNER, SubMsg::new(invalid), 0)
                .is_err()
        );
        assert_eq!(dispatch.changes.iter().count(), 0);
    }
    for message in [
        envelope(SIGNER, "85802137"),
        CosmosMsg::Distribution(DistributionMsg::FundCommunityPool {
            amount: vec![
                Funds::new(85_802_136u128, TOKEN),
                Funds::new(0u128, "uosmo"),
                Funds::new(1u128, TOKEN),
            ],
        }),
    ] {
        let mut changes = Changes::default();
        // The contract paid the trader before making the contribution.
        balances::adjust(
            &store,
            &mut changes,
            &sender,
            TOKEN,
            &Int::from_i64(-85_544_731_155),
        )?;
        let mut dispatch = Dispatch::new(&store, &mut changes, &mut vm, 2, header, &mut touched);
        dispatch.events.start()?;
        let reply = dispatch
            .dispatch_child(SIGNER, SubMsg::reply_on_success(message, 11), 0)?
            .context("expected a reply")?;
        let SubMsgResult::Ok(ok) = reply.result else {
            bail!("funding failed")
        };
        assert!(ok.events.is_empty());
        assert_eq!(ok.msg_responses.len(), 1);
        assert_eq!(ok.msg_responses[0].type_url, format!("{FUND}Response"));
        assert!(ok.msg_responses[0].value.is_empty());
        let events = dispatch.events.finish();
        assert_eq!(
            events.iter().map(|e| e.ty.as_str()).collect::<Vec<_>>(),
            ["coin_spent", "coin_received", "transfer"]
        );
        assert_eq!(events[2].attributes[0].value, format!("85802137{TOKEN}"));
        assert_eq!(changes.iter().count(), 5);
        for address in [&sender[..], &distribution[..]] {
            let key = [balances::prefix(address)?, TOKEN.as_bytes().to_vec()].concat();
            assert_eq!(changes.get(&store, "bank", &key)?, after.get("bank", &key)?);
        }
        assert_eq!(
            changes.get(&store, "distribution", &[0])?,
            after.get("distribution", &[0])?
        );
    }
    Ok(())
}

#[test]
fn direct_and_delegated_contributions_see_pending_balances_and_pool_credits() -> Result<()> {
    use crate::replay::{Any, run_messages};
    use celestia_proto::cosmos::authz::v1beta1::MsgExec;
    let rpc = Recording(serde_json::from_str(include_str!(
        "../../../../../osmosis-verify/tests/fixtures/community-pool-79266404.json"
    ))?);
    let hash = hex::decode("88551FE708DC20B7762166EB84C7852C02C7D60B2E3DBD7BC047FD82D8EB9B57")?;
    let mut follower = Follower::for_replay(&rpc, 79_266_404, &hash, Config::default())?;
    let clock = ctypes::Time::from_unix(1_798_394_000, 0);
    let verified = follower.advance(&rpc, clock)?;
    let next = follower.advance(&rpc, clock)?;
    let parent = State::new(&rpc, &verified);
    let after = State::new(&rpc, &next);
    let header = &verified.block().header;
    let dir = tempfile::tempdir()?;
    let mut vm = Runtime::new(dir.path(), header)?;
    let mut prior = Changes::default();
    let sender = balances::address(SIGNER)?;
    balances::adjust(
        &parent,
        &mut prior,
        &sender,
        TOKEN,
        &Int::from_i64(-85_544_731_155),
    )?;
    let store = prior.overlay(&parent);
    let part = |n: &str| MsgFundCommunityPool {
        depositor: SIGNER.into(),
        amount: vec![BankCoin {
            denom: TOKEN.into(),
            amount: n.into(),
        }],
    };
    let exec = MsgExec {
        grantee: SIGNER.into(),
        msgs: vec![celestia_proto::Any::pack(&part("137"))],
    };
    let mut tx = tx::Authenticated {
        sender: SIGNER.into(),
        address: sender,
        messages: vec![
            Any {
                type_url: FUND.into(),
                value: part("85802000").encode_to_vec(),
            },
            Any {
                type_url: EXEC.into(),
                value: exec.encode_to_vec(),
            },
        ],
        gas_wanted: 1_000_000,
    };
    let result = run_messages(&store, header, &tx, Some(&mut vm), 2)?;
    assert_eq!(result.receipt.code, 0);
    assert_eq!(
        result.changes.get(&store, "distribution", &[0])?,
        after.get("distribution", &[0])?
    );
    for account in [&tx.address[..], &balances::module("distribution")[..]] {
        let key = [balances::prefix(account)?, TOKEN.as_bytes().to_vec()].concat();
        assert_eq!(
            result.changes.get(&store, "bank", &key)?,
            after.get("bank", &key)?
        );
    }
    // Unlike a native Wasm amount list, raw SDK coins must already be
    // sorted and unique. A failed contribution publishes no staged debit.
    let mut duplicate = part("1");
    duplicate.amount.extend(part("2").amount);
    tx.messages[0].value = duplicate.encode_to_vec();
    assert!(run_messages(&store, header, &tx, Some(&mut vm), 2).is_err());
    Ok(())
}
