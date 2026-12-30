//! SDK gas for direct ICS-20 sends. Escrow and burns share the same
//! rate limiter and packet path. Charge intermediate writes even if
//! they leave the final state unchanged.

use super::{KV, Meter, balances};
use crate::replay::ibc::transfer::SendRoute;
use anyhow::{Context as _, Result, ensure};
use celestia_proto::ibc::applications::transfer::v1::MsgTransfer;
use celestia_proto::ibc::core::channel::v1::Packet;
use cosmos_sdk_gas::TransactionGas;
use cosmos_sdk_ibc::{
    host,
    transfer::{self, PORT_ID, SendAction, SendAmount},
};
use cosmos_sdk_math::Int;
use cosmos_sdk_store::{bank, wasmd};
use osmosis_state::{Changes, Store};

impl Meter {
    // A callback has its own meter, bounded by the transaction's remaining gas.
    // Neither the per-call cap nor a failed callback replenishes the parent.
    pub(in crate::replay) fn listener_limit(&self, cap: u64) -> u64 {
        self.0.remaining().unwrap_or(cap).min(cap)
    }

    fn transfer_result<T>(&self, result: Result<T>) -> Result<T> {
        if self.0.first_out_of_gas().is_some() {
            return Err(crate::wasm::TransferOutOfGas(Some(self.0.consumed())).into());
        }
        result
    }

    pub(in crate::replay) fn listener(
        &mut self,
        store: &impl Store,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        let result = self.get(store, cosmos_sdk_store::tokenfactory::STORE, key);
        self.transfer_result(result)
    }

    pub(in crate::replay) fn charge_listener(&mut self, used: u64) -> Result<()> {
        let result = self
            .0
            .consume(used, "track before send gas")
            .map_err(|err| anyhow::anyhow!("listener gas: {err:?}"));
        self.transfer_result(result)
    }

    pub(in crate::replay) fn begin_transfer(
        &mut self,
        store: &impl Store,
        msg: &MsgTransfer,
        action: SendAction,
    ) -> Result<()> {
        let result = self.before_bank(store, msg, action);
        self.transfer_result(result)
    }

    // Only enter after the debit is valid. A missing proof or malformed
    // amount remains a replay error, never a contract rejection.
    pub(in crate::replay) fn begin_limit(
        mut self,
        store: &impl Store,
        debits: &Changes,
        msg: &MsgTransfer,
        value: &Int,
        action: SendAction,
        limiter: &str,
    ) -> Result<TransactionGas> {
        let result = self.after_bank(store, debits, msg, value, action, limiter);
        self.transfer_result(result)?;
        Ok(self.0)
    }

    pub(in crate::replay) fn finish_send(
        gas: TransactionGas,
        store: &impl Store,
        packet: &Packet,
        route: &SendRoute,
    ) -> Result<i64> {
        let mut meter = Self(gas);
        let result = meter.send_packet(store, packet, route);
        meter.transfer_result(result)?;
        Ok(i64::try_from(meter.0.consumed())?)
    }

    fn send_packet(
        &mut self,
        store: &impl Store,
        packet: &Packet,
        route: &SendRoute,
    ) -> Result<()> {
        let channel = &packet.source_channel;
        self.read(store, "ibc", &host::channel_key(PORT_ID, channel))?;
        let forward = cosmos_sdk_capability::fwd_capability_key("ibc", route.capability);
        self.cached(
            &forward,
            host::channel_capability_path(PORT_ID, channel).as_bytes(),
        )?;
        let seq = host::next_sequence_send_key(PORT_ID, channel);
        self.read(store, "ibc", &seq)?;
        self.read(store, "ibc", &host::connection_key(&route.connection_id))?;

        // GetClientStatus reads the parameters and latest consensus state.
        // GetTimestampAtHeight then reads the client and the same state again.
        let client = host::full_client_state_key(&route.client_id);
        let consensus = host::full_consensus_state_key(&route.client_id, route.latest);
        let raw_client = self.read(store, "ibc", &client)?;
        self.read(store, "ibc", cosmos_sdk_ibc::client::PARAMS_KEY)?;
        let raw_consensus = self.read(store, "ibc", &consensus)?;
        self.cached(&client, &raw_client)?;
        self.cached(&consensus, &raw_consensus)?;

        self.set(&seq, &packet.sequence.wrapping_add(1).to_be_bytes())?;
        let commitment = host::packet_commitment_key(PORT_ID, channel, packet.sequence);
        // The commitment is always a SHA-256 digest. We already computed
        // and stored its value when executing the send.
        self.set(&commitment, &[0; 32])?;
        self.read(store, "params", super::SMART_ACTIVE)?;
        Ok(())
    }

    fn before_bank(
        &mut self,
        store: &impl Store,
        msg: &MsgTransfer,
        action: SendAction,
    ) -> Result<()> {
        let token = msg.token.as_ref().context("missing transfer token")?;
        let denom = &token.denom;
        let owner = balances::address(&msg.sender)?;
        self.read(store, PORT_ID, transfer::PARAMS_KEY)?;
        self.send_enabled(store, denom)?;
        self.read(
            store,
            "ibc",
            &host::channel_key(PORT_ID, &msg.source_channel),
        )?;
        let path = host::channel_capability_path(PORT_ID, &msg.source_channel);
        let cap = cosmos_sdk_capability::rev_capability_key(PORT_ID, &path);
        // The verified owners populate an in-memory big-endian uint64.
        self.cached(&cap, &[0; 8])?;
        if let Some(hash) =
            transfer::voucher_hash(denom).map_err(|err| anyhow::Error::msg(err.to_string()))?
        {
            self.read(store, PORT_ID, &crate::IBC_HOST.denom_key(&hash))?;
        }
        if crate::IBC_HOST.send_amount(&token.amount) == SendAmount::TotalBalance {
            let key = bank::balance_key(
                &cosmos_sdk_store::length_prefixed(&owner)?,
                denom.as_bytes(),
            );
            self.read(store, "bank", &key)?;
        }
        // SendCoinsFromAccountToModule resolves the receiving module first.
        if matches!(action, SendAction::Burn) {
            self.account(store, &balances::module(PORT_ID))?;
        }
        Ok(())
    }

    fn after_bank(
        &mut self,
        store: &impl Store,
        debits: &Changes,
        msg: &MsgTransfer,
        value: &Int,
        action: SendAction,
        limiter: &str,
    ) -> Result<()> {
        let denom = &msg.token.as_ref().context("missing transfer token")?.denom;
        let owner = balances::address(&msg.sender)?;
        let after = debits.overlay(store);
        match action {
            SendAction::Burn => self.burn_voucher(store, &after, &owner, denom, value)?,
            SendAction::Escrow(address) => self.escrow(store, &after, &owner, &address, denom)?,
        }
        self.limiter_setup(store, limiter)
    }

    fn escrow(
        &mut self,
        store: &impl Store,
        after: &impl Store,
        owner: &[u8],
        address: &[u8],
        denom: &str,
    ) -> Result<()> {
        ensure!(owner != address, "expected a user escrow transfer");
        self.account(store, owner)?;
        self.denom_balance(store, after, owner, denom)?;
        self.denom_balance(store, after, address, denom)?;
        self.recipient_account(store, after, address)?;

        let key = transfer::total_escrow_for_denom_key(denom);
        self.get(store, PORT_ID, &key)?;
        self.set(&key, &crate::replay::read(after, PORT_ID, &key)?)
    }

    fn burn_voucher(
        &mut self,
        store: &impl Store,
        after: &impl Store,
        owner: &[u8],
        denom: &str,
        value: &Int,
    ) -> Result<()> {
        let module = balances::module(PORT_ID);
        ensure!(owner != module, "expected a user voucher return");

        self.account(store, owner)?;

        let mut credit = Changes::default();
        balances::adjust(store, &mut credit, &module, denom, value)?;
        let middle = credit.overlay(store);
        self.denom_balance(store, after, owner, denom)?;
        self.denom_balance(store, &middle, &module, denom)?;
        self.charge(KV.has())?;
        self.account(store, &module)?;
        self.account(store, &module)?;
        self.denom_balance(&middle, after, &module, denom)?;
        let supply = bank::denom_key(bank::SUPPLY, denom.as_bytes());
        self.read(store, "bank", &supply)?;
        match after.get("bank", &supply)? {
            Some(raw) => self.set(&supply, &raw)?,
            None => self.charge(KV.delete())?,
        }
        Ok(())
    }

    fn limiter_setup(&mut self, store: &impl Store, limiter: &str) -> Result<()> {
        self.read(store, "params", b"rate-limited-ibc/contract")?;
        self.sudo_setup(store, limiter)
    }

    pub(in crate::replay) fn missing_contract(
        mut self,
        store: &impl Store,
        addr: &[u8],
    ) -> Result<u64> {
        ensure!(
            self.get(store, wasmd::STORE, &wasmd::contract_key(addr))?
                .is_none(),
            "expected missing contract"
        );
        Ok(self.0.consumed())
    }

    pub(in crate::replay) fn sudo_meter(
        mut self,
        store: &impl Store,
        contract: &str,
    ) -> Result<TransactionGas> {
        self.sudo_setup(store, contract)?;
        Ok(self.0)
    }

    fn sudo_setup(&mut self, store: &impl Store, contract: &str) -> Result<()> {
        self.wasm_setup(store, contract, "Loading CosmWasm module: sudo")
    }

    pub(super) fn wasm_setup(
        &mut self,
        store: &impl Store,
        contract: &str,
        descriptor: &'static str,
    ) -> Result<()> {
        let addr = balances::address(contract)?;
        self.read(store, wasmd::STORE, &wasmd::contract_key(&addr))?;
        let id = crate::wasm::contract_code_id(store, &addr)?;
        self.read(store, wasmd::STORE, &wasmd::code_key(id))?;
        self.charge(KV.has())?;
        // Osmosis v33 does not install wasmd's TxContractsDecorator.
        // The keeper's pin index alone determines the setup discount.
        let pinned = store.get(wasmd::STORE, &wasmd::pin_key(id))?.is_some();
        self.0
            .consume(cosmos_sdk_wasmd::events::setup_cost(pinned), descriptor)
            .map_err(|e| anyhow::anyhow!("contract setup gas: {e:?}"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use celestia_proto::cosmos::base::v1beta1::Coin;
    use cosmos_sdk_store::auth;

    // Each hook gets the smaller of the 500,000-gas cap and the
    // parent's remaining budget. The next call includes the previous debit.
    #[test]
    fn before_send_meter_keeps_the_transaction_limit() -> Result<()> {
        let mut gas = Meter::new(530_000);
        assert_eq!(gas.listener_limit(500_000), 500_000);
        gas.charge_listener(60_000)?;
        assert_eq!(gas.listener_limit(500_000), 470_000);
        gas.charge_listener(470_000)?;
        assert_eq!(gas.listener_limit(500_000), 0);
        let err = gas
            .charge_listener(1)
            .err()
            .context("accepted child gas overrun")?;
        assert_eq!(
            err.downcast_ref::<crate::wasm::TransferOutOfGas>()
                .context("missing transfer failure")?
                .0,
            Some(530_001)
        );
        Ok(())
    }

    // Model the encoded lengths observed in the v33 keeper trace at
    // 79,270,125. Only the bank amounts and code ID need decoding here.
    const USER: &str = "osmo1g32lq8few2695px392lfm2z76dux7t2ym0hj56";
    const LIMITER: &str = "osmo17r7qdw2zk6jyw62cvwm6flmhtj9q7zd26r8zc6sqyf0pnaq46cfss8hgxg";

    struct Parent {
        pinned: bool,
    }

    impl Store for Parent {
        fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
            let account = balances::address(USER)?;
            let module = balances::module(PORT_ID);
            Ok(match (store, key.len()) {
                ("transfer", 6) => Some(vec![0; 4]),
                ("transfer", 33) => Some(vec![0; 27]),
                ("bank", 1) => Some(vec![0; 2]),
                ("bank", 69) if key[0] == bank::SEND_ENABLED => None,
                ("bank", 69) if key[0] == bank::SUPPLY => Some(b"3000000000000".to_vec()),
                ("bank", 90) if key[2..22] == account => Some(b"2917261".to_vec()),
                ("bank", 90) if key[2..22] == module => None,
                ("ibc", 45) => Some(vec![0; 52]),
                ("acc", _) if key == auth::account_key(&account) => Some(vec![0; 161]),
                ("acc", _) if key == auth::account_key(&module) => Some(vec![0; 115]),
                ("tokenfactory", 90) => None,
                ("params", 25) => Some(vec![0; 65]),
                ("wasm", 33) => {
                    let mut record = vec![8, 0xf1, 0x0e, 0x12, 119];
                    record.resize(124, b'a');
                    Some(record)
                }
                ("wasm", _) if key == wasmd::code_key(1905) => Some(vec![0; 83]),
                ("wasm", _) if key == wasmd::pin_key(1905) => self.pinned.then(|| vec![1]),
                _ => anyhow::bail!("unexpected {store} key {key:?}"),
            })
        }
    }

    #[test]
    fn voucher_burn_includes_transient_module_balance_and_setup() -> Result<()> {
        let denom = format!("ibc/{}", "AB".repeat(32));
        let value = Int::from_u64(2_917_261);
        let msg = MsgTransfer {
            source_port: PORT_ID.into(),
            source_channel: "channel-0".into(),
            token: Some(Coin {
                denom: denom.clone(),
                amount: value.to_string(),
            }),
            sender: USER.into(),
            ..Default::default()
        };
        let mut debits = Changes::default();
        balances::burn(
            &Parent { pinned: true },
            &mut debits,
            &balances::address(USER)?,
            &denom,
            &value,
        )?;
        let run = |msg: &MsgTransfer, pinned, limit| {
            let mut meter = Meter(TransactionGas::new(limit));
            assert!(meter.0.consume(75_046, "ante").is_ok());
            meter.begin_transfer(&Parent { pinned }, msg, SendAction::Burn)?;
            meter.denom_hooks(&Parent { pinned }, &denom)?;
            meter.begin_limit(
                &Parent { pinned },
                &debits,
                msg,
                &value,
                SendAction::Burn,
                LIMITER,
            )
        };
        assert_eq!(run(&msg, true, 121_282)?.consumed(), 121_282);
        assert!(run(&msg, true, 121_281).is_err_and(|e| e.is::<crate::wasm::TransferOutOfGas>()));
        assert_eq!(run(&msg, false, 179_282)?.consumed(), 179_282);
        assert!(run(&msg, false, 179_281).is_err_and(|e| e.is::<crate::wasm::TransferOutOfGas>()));
        // Sending the entire balance reads the 90-byte balance key and
        // seven-byte value once more before burning the same amount.
        let mut all = msg;
        all.token.as_mut().context("missing token")?.amount =
            "115792089237316195423570985008687907853269984665640564039457584007913129639935".into();
        assert_eq!(run(&all, true, 122_573)?.consumed(), 122_573);
        Ok(())
    }

    // Store lengths and gas boundaries from the native escrow send at
    // 79,267,171. Both accounts already exist and retain nonzero balances.
    #[test]
    fn native_escrow_charges_the_aggregate_and_existing_recipient() -> Result<()> {
        const DENOM: &str = "uosmo";
        const CHANNEL: &str = "channel-216";

        struct EscrowState;
        impl Store for EscrowState {
            fn get(&self, store: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
                let owner = balances::address(USER)?;
                let escrow = transfer::escrow_address(PORT_ID, CHANNEL);
                Ok(match (store, key.len()) {
                    ("bank", 6) if key[0] == bank::SEND_ENABLED => None,
                    ("bank", 27) if key[2..22] == owner => Some(b"12345678".to_vec()),
                    ("bank", 27) if key[2..22] == escrow => Some(b"123456789012".to_vec()),
                    ("transfer", 25) if key == transfer::total_escrow_for_denom_key(DENOM) => {
                        Some(vec![0; 15])
                    }
                    ("tokenfactory", 27) => None,
                    ("ibc", 47) => Some(vec![0; 54]),
                    ("acc", _) if key == auth::account_key(&owner) => Some(vec![0; 160]),
                    ("acc", _) if key == auth::account_key(&escrow) => Some(vec![0; 81]),
                    _ => return Parent { pinned: true }.get(store, key),
                })
            }
        }
        let owner = balances::address(USER)?;
        let address = transfer::escrow_address(PORT_ID, CHANNEL);
        let value = Int::from_u64(1);
        let msg = MsgTransfer {
            source_port: PORT_ID.into(),
            source_channel: CHANNEL.into(),
            token: Some(Coin {
                denom: DENOM.into(),
                amount: value.to_string(),
            }),
            sender: USER.into(),
            ..Default::default()
        };
        let mut debits = Changes::default();
        balances::transfer(&EscrowState, &mut debits, &owner, &address, DENOM, &value)?;
        debits.set(
            PORT_ID,
            transfer::total_escrow_for_denom_key(DENOM),
            vec![1; 15],
        );
        let run = |limit| {
            let mut meter = Meter(TransactionGas::new(limit));
            assert!(meter.0.consume(106_916, "ante").is_ok());
            meter.begin_transfer(&EscrowState, &msg, SendAction::Escrow(address))?;
            meter.denom_hooks(&EscrowState, DENOM)?;
            meter.begin_limit(
                &EscrowState,
                &debits,
                &msg,
                &value,
                SendAction::Escrow(address),
                LIMITER,
            )
        };
        assert_eq!(run(142_629)?.consumed(), 142_629);
        assert!(run(142_628).is_err_and(|e| e.is::<crate::wasm::TransferOutOfGas>()));
        Ok(())
    }

    // Record sizes and intermediate totals come from the v33 keeper
    // at 79,270,134. Six more bytes in the consensus value cost 36 gas
    // because the status and timestamp paths each read that record.
    #[test]
    fn send_packet_charge_includes_both_client_lookups_and_the_post_handler() -> Result<()> {
        use cosmos_sdk_ibc::Height;

        struct PacketState {
            extra: usize,
        }
        impl Store for PacketState {
            fn get(&self, name: &str, key: &[u8]) -> Result<Option<Vec<u8>>> {
                let size = match (name, key) {
                    ("ibc", b"channelEnds/ports/transfer/channels/channel-0") => 52,
                    ("ibc", b"nextSequenceSend/ports/transfer/channels/channel-0") => 8,
                    ("ibc", b"connections/connection-1") => 100,
                    ("ibc", b"clients/07-tendermint-1/clientState") => 180,
                    ("ibc", b"clientParams") => 31,
                    ("ibc", b"clients/07-tendermint-1/consensusStates/4-34528793") => {
                        133 + self.extra
                    }
                    ("params", b"smartaccount/IsSmartAccountActive") => 4,
                    _ => anyhow::bail!("unexpected store key {name} {key:?}"),
                };
                Ok(Some(vec![1; size]))
            }
        }
        let packet = Packet {
            sequence: 4_667_921,
            source_port: "transfer".into(),
            source_channel: "channel-0".into(),
            ..Packet::default()
        };
        let route = SendRoute {
            connection_id: "connection-1".into(),
            client_id: "07-tendermint-1".into(),
            latest: Height::new(4, 34_528_793),
            capability: 2,
            callback: false,
        };
        let run = |limit, extra| -> Result<i64> {
            let mut gas = TransactionGas::new(limit);
            assert_eq!(gas.consume(216_811, "through contract events"), Ok(()));
            Meter::finish_send(gas, &PacketState { extra }, &packet, &route)
        };
        assert_eq!(run(239_076, 0)?, 239_076);
        assert_eq!(run(239_112, 6)?, 239_112);
        for limit in [216_812, 229_375, 237_964, 239_075] {
            assert!(run(limit, 0).is_err_and(|e| e.is::<crate::wasm::TransferOutOfGas>()));
        }
        Ok(())
    }
}
