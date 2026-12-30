// Run from the Osmosis v33.0.0 module. The application supplies its
// module blocklist, the SDK handles each message in a fresh cache.
// Pass vesting for timed grants or schedules for periodic grants and permanent locks.
// Pass multidenom for bank messages with different coin sets per output.
// Compare the status and committed accounts and balances byte for byte.
package main

import (
	"bytes"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"os"
	"time"

	sdkerrors "cosmossdk.io/errors"
	"cosmossdk.io/log"
	store "cosmossdk.io/store/types"
	"github.com/cosmos/cosmos-sdk/codec"
	addr "github.com/cosmos/cosmos-sdk/codec/address"
	codectypes "github.com/cosmos/cosmos-sdk/codec/types"
	crypto "github.com/cosmos/cosmos-sdk/crypto/codec"
	"github.com/cosmos/cosmos-sdk/runtime"
	"github.com/cosmos/cosmos-sdk/testutil"
	sdk "github.com/cosmos/cosmos-sdk/types"
	authkeeper "github.com/cosmos/cosmos-sdk/x/auth/keeper"
	auth "github.com/cosmos/cosmos-sdk/x/auth/types"
	"github.com/cosmos/cosmos-sdk/x/auth/vesting"
	vest "github.com/cosmos/cosmos-sdk/x/auth/vesting/types"
	bankkeeper "github.com/cosmos/cosmos-sdk/x/bank/keeper"
	bank "github.com/cosmos/cosmos-sdk/x/bank/types"
	"github.com/osmosis-labs/osmosis/v33/app"
	"github.com/osmosis-labs/osmosis/v33/app/params"
)

func must(err error) {
	if err != nil {
		panic(err)
	}
}

type records map[string]string

func snapshot(ctx sdk.Context, keys map[string]*store.KVStoreKey) records {
	rows := records{}
	for name, key := range keys {
		it := ctx.KVStore(key).Iterator(nil, nil)
		for ; it.Valid(); it.Next() {
			rows[fmt.Sprintf("%s/%x", name, it.Key())] = hex.EncodeToString(it.Value())
		}
		must(it.Close())
	}
	return rows
}

// A dash denotes a deletion. An empty string is a stored empty value.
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

type outcome struct {
	Name, Type, Request string
	Amino               json.RawMessage `json:"Amino,omitempty"`
	Code                uint32
	Final               records
}

type fixture struct {
	Time   int64
	Sender string
	Parent records
	Cases  []outcome
}

func coins(n int64) sdk.Coins {
	return sdk.NewCoins(sdk.NewInt64Coin("uosmo", n))
}

func main() {
	params.SetAddressPrefixes()
	keys := store.NewKVStoreKeys("acc", "bank")
	ctx := testutil.DefaultContextWithKeys(keys, nil, nil).WithBlockHeight(41).WithBlockTime(time.Unix(1749999999, 123456789).UTC())
	registry := codectypes.NewInterfaceRegistry()
	crypto.RegisterInterfaces(registry)
	auth.RegisterInterfaces(registry)
	vest.RegisterInterfaces(registry)
	cdc := codec.NewProtoCodec(registry)
	gov := auth.NewModuleAddress("gov").String()
	protorev := auth.NewModuleAddress("protorev").String()
	permissions := map[string][]string{"gov": {auth.Burner}, "protorev": {auth.Minter, auth.Burner}}
	ak := authkeeper.NewAccountKeeper(cdc, runtime.NewKVStoreService(keys["acc"]), auth.ProtoBaseAccount, permissions, addr.NewBech32Codec("osmo"), "osmo", gov)
	var osmo app.OsmosisApp
	bk := bankkeeper.NewBaseKeeper(cdc, runtime.NewKVStoreService(keys["bank"]), ak, osmo.BlockedAddrs(), gov, log.NewNopLogger())
	bk.SetHooks(bank.NewMultiBankHooks())
	ak.GetModuleAccount(ctx, "gov")
	ak.GetModuleAccount(ctx, "protorev")
	account := func(n byte) sdk.AccAddress { return bytes.Repeat([]byte{n}, 20) }
	owner := account(1)
	for _, op := range []sdk.AccAddress{owner, account(2)} {
		ak.SetAccount(ctx, ak.NewAccountWithAddress(ctx, op))
	}
	sender, existing, other := owner.String(), account(2).String(), account(3).String()
	mode := "bank"
	if len(os.Args) == 2 {
		mode = os.Args[1]
	}
	gen := bank.DefaultGenesisState()
	gen.Balances = []bank.Balance{{Address: sender, Coins: coins(100)}}
	if mode == "multidenom" {
		gen.Balances[0].Coins = sdk.Coins{sdk.NewInt64Coin("uatom", 60), sdk.NewInt64Coin("uosmo", 100), sdk.NewInt64Coin("uother", 99)}
	}
	bk.InitGenesis(ctx, gen)
	transfers := bankkeeper.NewMsgServerImpl(bk)
	grants := vesting.NewMsgServerImpl(ak, bk)
	amino := codec.NewLegacyAmino()
	vest.RegisterLegacyAminoCodec(amino)
	if mode == "multidenom" {
		bank.RegisterLegacyAminoCodec(amino)
	}
	if mode == "vesting" || mode == "schedules" || mode == "multidenom" {
		bk.SetSendEnabled(ctx, "udisabled", false)
	}
	f := fixture{Time: ctx.BlockTime().Unix(), Sender: sender, Parent: snapshot(ctx, keys)}
	handle := func(name string, msg sdk.Msg) {
		working, _ := ctx.CacheContext()
		row := outcome{Name: name, Type: sdk.MsgTypeURL(msg), Request: hex.EncodeToString(cdc.MustMarshal(msg))}
		var err error
		switch m := msg.(type) {
		case *bank.MsgSend:
			_, err = transfers.Send(working, m)
		case *bank.MsgMultiSend:
			if mode == "multidenom" {
				row.Amino = amino.MustMarshalJSON(m)
			}
			_, err = transfers.MultiSend(working, m)
		case *vest.MsgCreateVestingAccount:
			row.Amino = amino.MustMarshalJSON(m)
			_, err = grants.CreateVestingAccount(working, m)
		case *vest.MsgCreatePermanentLockedAccount:
			row.Amino = amino.MustMarshalJSON(m)
			_, err = grants.CreatePermanentLockedAccount(working, m)
		case *vest.MsgCreatePeriodicVestingAccount:
			row.Amino = amino.MustMarshalJSON(m)
			_, err = grants.CreatePeriodicVestingAccount(working, m)
		default:
			panic("unsupported case")
		}
		if err != nil {
			_, row.Code, _ = sdkerrors.ABCIInfo(err, false)
			row.Final = records{}
		} else {
			row.Final = changes(f.Parent, snapshot(working, keys))
		}
		f.Cases = append(f.Cases, row)
	}
	switch mode {
	case "multidenom":
		atom := func(n int64) sdk.Coin { return sdk.NewInt64Coin("uatom", n) }
		osmo := func(n int64) sdk.Coin { return sdk.NewInt64Coin("uosmo", n) }
		extra := func(n int64) sdk.Coin { return sdk.NewInt64Coin("uother", n) }
		pay := func(to string, amounts ...sdk.Coin) bank.Output { return bank.Output{Address: to, Coins: amounts} }
		multi := func(name string, amounts sdk.Coins, to ...bank.Output) {
			handle(name, &bank.MsgMultiSend{Inputs: []bank.Input{{Address: sender, Coins: amounts}}, Outputs: to})
		}
		all := sdk.Coins{atom(60), osmo(100), extra(99)}
		multi("split", all, pay(other, extra(99)), pay(existing, atom(60), osmo(100)))
		multi("repeat", all, pay(other, atom(10), extra(60)), pay(other, osmo(100)), pay(account(4).String(), atom(50), extra(39)))
		multi("self", all, pay(sender, atom(15), extra(98)), pay(existing, atom(45), osmo(100), extra(1)))
		multi("one-voucher", sdk.Coins{atom(60)}, pay(protorev, atom(60)))
		multi("different-totals", all, pay(other, atom(60), osmo(99), extra(99)))
		multi("different-denoms", sdk.Coins{atom(5)}, pay(other, extra(5)))
		multi("not-enough", sdk.Coins{atom(2), osmo(101)}, pay(other, atom(2), osmo(101)))
		multi("blocked", all, pay(other, atom(60)), pay(gov, osmo(100), extra(99)))
		disabled := sdk.NewInt64Coin("udisabled", 1)
		multi("disabled-before-blocked", sdk.Coins{atom(1), disabled}, pay(gov, atom(1), disabled))
		multi("unsorted", sdk.Coins{osmo(1), atom(1)}, pay(other, atom(1), osmo(1)))
		multi("duplicate", sdk.Coins{atom(2)}, pay(other, atom(1), atom(1)))
		multi("nonpositive", sdk.Coins{atom(2)}, pay(other, atom(2), osmo(0)))
		multi("no-coins", all, pay(other))
		multi("no-payees", all)
		handle("two-senders", &bank.MsgMultiSend{Inputs: []bank.Input{{Address: sender, Coins: all}, {Address: existing, Coins: coins(1)}}})
		handle("missing", &bank.MsgMultiSend{})
	case "bank":
		for _, dst := range []struct{ name, to string }{{"blocked", gov}, {"allowed", protorev}, {"new", other}, {"existing", existing}} {
			handle("send-"+dst.name, &bank.MsgSend{FromAddress: sender, ToAddress: dst.to, Amount: coins(10)})
			handle("multi-"+dst.name, &bank.MsgMultiSend{Inputs: []bank.Input{{Address: sender, Coins: coins(25)}}, Outputs: []bank.Output{{Address: other, Coins: coins(15)}, {Address: dst.to, Coins: coins(10)}}})
		}
		handle("blocked-before-debit", &bank.MsgSend{FromAddress: sender, ToAddress: gov, Amount: coins(101)})
		handle("multi-before-debit", &bank.MsgMultiSend{Inputs: []bank.Input{{Address: sender, Coins: coins(101)}}, Outputs: []bank.Output{{Address: gov, Coins: coins(101)}}})
	case "vesting":
		for _, tc := range []struct {
			name, to   string
			value, end int64
			delayed    bool
		}{
			{"continuous", other, 10, f.Time + 3600, false},
			{"delayed", other, 100, f.Time + 3600, true},
			{"past", other, 10, 1, false},
			{"equal", other, 10, f.Time, false},
			{"invalid", other, 10, 0, false},
			{"invalid-blocked", gov, 10, -1, true},
			{"blocked", gov, 10, f.Time + 3600, false},
			{"module-exists", protorev, 10, f.Time + 3600, false},
			{"account-exists", existing, 10, f.Time + 3600, true},
			{"self", sender, 10, f.Time + 3600, true},
			{"unfunded", other, 101, f.Time + 3600, true},
		} {
			handle(tc.name, &vest.MsgCreateVestingAccount{FromAddress: sender, ToAddress: tc.to, Amount: coins(tc.value), EndTime: tc.end, Delayed: tc.delayed})
		}
		for _, tc := range []struct {
			name, to string
			amount   sdk.Coins
		}{
			{"disabled", gov, sdk.Coins{sdk.NewInt64Coin("udisabled", 1)}},
			{"second-debit", other, sdk.Coins{sdk.NewInt64Coin("uosmo", 1), sdk.NewInt64Coin("uother", 2)}},
			{"unsorted", other, sdk.Coins{sdk.NewInt64Coin("uother", 2), sdk.NewInt64Coin("uosmo", 1)}},
			{"empty", other, nil},
			{"zero", other, sdk.Coins{sdk.NewInt64Coin("uosmo", 0)}},
		} {
			handle(tc.name, &vest.MsgCreateVestingAccount{FromAddress: sender, ToAddress: tc.to, Amount: tc.amount, EndTime: f.Time + 1})
		}
	case "schedules":
		disabled := sdk.Coins{sdk.NewInt64Coin("udisabled", 1)}
		unsorted := sdk.Coins{sdk.NewInt64Coin("uother", 1), sdk.NewInt64Coin("uosmo", 1)}
		for _, tc := range []struct {
			name, to string
			amount   sdk.Coins
		}{
			{"ok", other, coins(10)},
			{"blocked", gov, coins(10)},
			{"exists", existing, coins(10)},
			{"module", protorev, coins(10)},
			{"unfunded", other, coins(101)},
			{"empty", other, nil},
			{"invalid", gov, unsorted},
			{"disabled", other, disabled},
			{"disabled-blocked", gov, disabled},
			{"disabled-existing", existing, disabled},
		} {
			handle("lock-"+tc.name, &vest.MsgCreatePermanentLockedAccount{FromAddress: sender, ToAddress: tc.to, Amount: tc.amount})
			handle("periodic-"+tc.name, &vest.MsgCreatePeriodicVestingAccount{FromAddress: sender, ToAddress: tc.to, StartTime: f.Time, VestingPeriods: []vest.Period{{Length: 30, Amount: tc.amount}}})
		}
		p := func(length, amount int64) vest.Period { return vest.Period{Length: length, Amount: coins(amount)} }
		for _, tc := range []struct {
			name, to string
			start    int64
			periods  []vest.Period
		}{
			{"future", other, f.Time + 100, []vest.Period{p(30, 10), p(30, 25), p(60, 10)}},
			{"past", other, 1, []vest.Period{p(1, 10), p(1, 15)}},
			{"overdrawn", other, 1, []vest.Period{p(1, 40), p(2, 61)}},
			{"start-before-amount", other, 0, []vest.Period{{Length: 1, Amount: unsorted}}},
			{"length-before-amount", other, 1, []vest.Period{{Length: 0, Amount: unsorted}}},
			{"bad-second-period", other, 1, []vest.Period{p(2, 25), p(-1, 4)}},
			{"no-periods", other, 1, nil},
			{"no-periods-blocked", gov, 1, nil},
			{"end-overflow", other, 1, []vest.Period{p(1<<63-1, 5)}},
			{"second-debit", other, 1, []vest.Period{p(1, 1), {Length: 1, Amount: sdk.Coins{sdk.NewInt64Coin("uother", 1)}}}},
		} {
			handle("periodic-"+tc.name, &vest.MsgCreatePeriodicVestingAccount{FromAddress: sender, ToAddress: tc.to, StartTime: tc.start, VestingPeriods: tc.periods})
		}
	default:
		panic("expected bank, multidenom, vesting or schedules")
	}
	enc := json.NewEncoder(os.Stdout)
	enc.SetIndent("", "  ")
	must(enc.Encode(f))
}
