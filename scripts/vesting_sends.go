// From the Osmosis v33.0.0 checkout, go run /path/to/scripts/vesting_sends.go.
// Use an isolated local chain. These test accounts have no external funds.
package main

import (
	"bytes"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"os"
	"time"

	sdkerrors "cosmossdk.io/errors"
	abci "github.com/cometbft/cometbft/abci/types"
	"github.com/cosmos/cosmos-sdk/client"
	"github.com/cosmos/cosmos-sdk/crypto/keys/secp256k1"
	sdk "github.com/cosmos/cosmos-sdk/types"
	"github.com/cosmos/cosmos-sdk/types/tx/signing"
	authsigning "github.com/cosmos/cosmos-sdk/x/auth/signing"
	auth "github.com/cosmos/cosmos-sdk/x/auth/types"
	vest "github.com/cosmos/cosmos-sdk/x/auth/vesting/types"
	"github.com/cosmos/cosmos-sdk/x/bank/testutil"
	bank "github.com/cosmos/cosmos-sdk/x/bank/types"
	"github.com/osmosis-labs/osmosis/v33/app"
)

const chain = "vesting-local-1"
const fee = 10000
const at = 1750000005

type records map[string]string
type receipt struct {
	Name, Tx string
	Code     uint32
	Gas      uint64
	Final    records
}

func must(err error) {
	if err != nil {
		panic(err)
	}
}

func native(n int64) sdk.Coins { return sdk.NewCoins(sdk.NewInt64Coin("uosmo", n)) }

func signed(ctx sdk.Context, cfg client.TxConfig, key *secp256k1.PrivKey, account sdk.AccountI, amount int64, mode signing.SignMode, msgs ...sdk.Msg) sdk.Tx {
	data := &signing.SingleSignatureData{SignMode: mode}
	sig := signing.SignatureV2{PubKey: key.PubKey(), Data: data, Sequence: account.GetSequence()}
	builder := cfg.NewTxBuilder()
	must(builder.SetMsgs(msgs...))
	builder.SetGasLimit(300000)
	builder.SetFeeAmount(native(amount))
	must(builder.SetSignatures(sig))
	signer := authsigning.SignerData{Address: account.GetAddress().String(), ChainID: chain, AccountNumber: account.GetAccountNumber(), Sequence: sig.Sequence}
	raw, err := authsigning.GetSignBytesAdapter(ctx, cfg.SignModeHandler(), mode, signer, builder.GetTx())
	must(err)
	data.Signature, err = key.Sign(raw)
	must(err)
	must(builder.SetSignatures(sig))
	return builder.GetTx()
}

// Keep the bank and auth inputs for the deterministic test accounts,
// omitting unrelated validators generated during the Go app's setup.
func capture(a *app.OsmosisApp, ctx sdk.Context, owners []sdk.AccAddress) records {
	out := records{}
	for _, name := range []string{"acc", "bank", "wasm", "params", "txfees"} {
		it := ctx.KVStore(a.GetKey(name)).Iterator(nil, nil)
		for ; it.Valid(); it.Next() {
			k, v := it.Key(), it.Value()
			include := false
			switch name {
			case "acc":
				include = bytes.Equal(k, []byte{0}) || bytes.Equal(k, []byte{2})
				for _, addr := range owners {
					include = include || bytes.Equal(k, append([]byte{1}, addr...)) || bytes.Equal(v, addr)
				}
			case "bank":
				include = len(k) > 0 && (k[0] == 5 || k[0] == 4)
				for _, addr := range owners {
					include = include || bytes.Contains(k, addr)
				}
			case "wasm":
				include = bytes.Equal(k, []byte{8})
			case "params":
				include = string(k) == "smartaccount/IsSmartAccountActive"
			case "txfees":
				include = string(k) == "base_denom"
			}
			if include {
				out[fmt.Sprintf("%s/%x", name, k)] = hex.EncodeToString(v)
			}
		}
		must(it.Close())
	}
	return out
}

func changes(before, after records) records {
	out := records{}
	for k, v := range after {
		if old, ok := before[k]; !ok || old != v {
			out[k] = v
		}
	}
	for k := range before {
		if _, ok := after[k]; !ok {
			out[k] = "-"
		}
	}
	return out
}

func main() {
	home, err := os.MkdirTemp("", "osmosis-bank-")
	must(err)
	defer os.RemoveAll(home)
	a := app.SetupWithCustomHomeAndChainId(false, home, chain)
	defer a.Close()
	_, err = a.FinalizeBlock(&abci.RequestFinalizeBlock{Height: 1, Time: time.Unix(at, 123456789).UTC()})
	must(err)
	ctx := a.GetContextForFinalizeBlock(nil)
	if ctx.BlockTime().Unix() != at || ctx.ChainID() != chain {
		panic("wrong app context")
	}
	must(a.TxFeesKeeper.SetBaseDenom(ctx, "uosmo"))
	cfg := app.MakeEncodingConfig().TxConfig
	ak, bk := a.AccountKeeper, a.BankKeeper
	dest := sdk.AccAddress(bytes.Repeat([]byte{0x44}, 20))
	ak.SetAccount(ctx, ak.NewAccountWithAddress(ctx, dest))
	collector := ak.GetModuleAccount(ctx, auth.FeeCollectorName)
	owners := []sdk.AccAddress{dest, collector.GetAddress()}
	names := []string{"continuous", "delayed", "periodic", "permanent"}
	var signers []*secp256k1.PrivKey
	for i, name := range names {
		key := secp256k1.GenPrivKeyFromSecret([]byte("osmosis-rs local vesting " + name))
		signers = append(signers, key)
		owner := sdk.AccAddress(key.PubKey().Address())
		owners = append(owners, owner)
		base := auth.NewBaseAccount(owner, nil, ak.NextAccountNumber(ctx), 0)
		if i%2 != 0 {
			must(base.SetPubKey(key.PubKey()))
		}
		grant := &vest.BaseVestingAccount{
			BaseAccount: base, OriginalVesting: sdk.NewCoins(sdk.NewInt64Coin("uatom", 100), sdk.NewInt64Coin("uosmo", 9000)),
			DelegatedVesting: native(1000), DelegatedFree: native(100), EndTime: at + 5,
		}
		switch name {
		case "continuous":
			ak.SetAccount(ctx, &vest.ContinuousVestingAccount{BaseVestingAccount: grant, StartTime: at - 5})
		case "delayed":
			ak.SetAccount(ctx, &vest.DelayedVestingAccount{BaseVestingAccount: grant})
		case "periodic":
			periods := []vest.Period{
				{Length: 5, Amount: native(3000)},
				{Length: 5, Amount: sdk.NewCoins(sdk.NewInt64Coin("uatom", 100), sdk.NewInt64Coin("uosmo", 6000))},
			}
			ak.SetAccount(ctx, &vest.PeriodicVestingAccount{BaseVestingAccount: grant, StartTime: at - 5, VestingPeriods: periods})
		case "permanent":
			grant.EndTime = 0
			ak.SetAccount(ctx, &vest.PermanentLockedAccount{BaseVestingAccount: grant})
		}
		must(testutil.FundAccount(ctx, bk, owner, sdk.NewCoins(sdk.NewInt64Coin("uatom", 120), sdk.NewInt64Coin("uosmo", 130000))))
	}
	prev := capture(a, ctx, owners)
	result := struct {
		Chain        string
		Height, Time int64
		Parent       records
		Cases        []receipt
	}{chain, ctx.BlockHeight(), ctx.BlockTime().Unix(), prev, nil}
	for i, key := range signers {
		owner := sdk.AccAddress(key.PubKey().Address())
		spendable := func(d string) int64 { return bk.SpendableCoin(ctx, owner, d).Amount.Int64() }
		deliver := func(label string, mode signing.SignMode, charge int64, msgs ...sdk.Msg) {
			account := ak.GetAccount(ctx, owner)
			tx := signed(ctx, cfg, key, account, charge, mode, msgs...)
			encoded, err := cfg.TxEncoder()(tx)
			must(err)
			gas, _, deliverErr := a.SimDeliver(cfg.TxEncoder(), tx)
			after := capture(a, ctx, owners)
			row := receipt{Name: names[i] + "/" + label, Tx: hex.EncodeToString(encoded), Gas: gas.GasUsed, Final: changes(prev, after)}
			if deliverErr != nil {
				_, row.Code, _ = sdkerrors.ABCIInfo(deliverErr, false)
			}
			result.Cases = append(result.Cases, row)
			prev = after
		}
		direct := signing.SignMode_SIGN_MODE_DIRECT
		msg := func(to sdk.AccAddress, n int64) *bank.MsgSend { return bank.NewMsgSend(owner, to, native(n)) }
		deliver("first", direct, fee, msg(dest, 100))
		deliver("one-over", direct, fee, msg(dest, spendable("uosmo")-fee+1))
		deliver("self", direct, fee, msg(owner, spendable("uosmo")-fee+1))
		deliver("batch", direct, fee, msg(dest, 17), msg(dest, spendable("uosmo")-fee))
		for _, extra := range []int64{1, 0} {
			value := sdk.NewCoins(sdk.NewInt64Coin("uatom", spendable("uatom")+extra), sdk.NewInt64Coin("uosmo", 100))
			multi := &bank.MsgMultiSend{
				Inputs:  []bank.Input{{Address: owner.String(), Coins: value}},
				Outputs: []bank.Output{{Address: dest.String(), Coins: value}},
			}
			deliver(fmt.Sprintf("multi-%d", extra), direct, fee, multi)
		}
		deliver("exact", signing.SignMode_SIGN_MODE_LEGACY_AMINO_JSON, fee, msg(dest, spendable("uosmo")-fee))
		deliver("fee", direct, fee, msg(dest, 1))
	}
	enc := json.NewEncoder(os.Stdout)
	enc.SetIndent("", "  ")
	must(enc.Encode(result))
}
