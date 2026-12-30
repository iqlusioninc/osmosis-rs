// Run from the Osmosis v33.0.0 module. The application supplies its
// module blocklist, the SDK handles each message in a fresh cache.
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
	gen := bank.DefaultGenesisState()
	gen.Balances = []bank.Balance{{Address: sender, Coins: coins(100)}}
	bk.InitGenesis(ctx, gen)
	transfers := bankkeeper.NewMsgServerImpl(bk)
	f := fixture{Time: ctx.BlockTime().Unix(), Sender: sender, Parent: snapshot(ctx, keys)}
	handle := func(name string, msg sdk.Msg) {
		working, _ := ctx.CacheContext()
		row := outcome{Name: name, Type: sdk.MsgTypeURL(msg), Request: hex.EncodeToString(cdc.MustMarshal(msg))}
		var err error
		switch m := msg.(type) {
		case *bank.MsgSend:
			_, err = transfers.Send(working, m)
		case *bank.MsgMultiSend:
			_, err = transfers.MultiSend(working, m)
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
	for _, dst := range []struct{ name, to string }{{"blocked", gov}, {"allowed", protorev}, {"new", other}, {"existing", existing}} {
		handle("send-"+dst.name, &bank.MsgSend{FromAddress: sender, ToAddress: dst.to, Amount: coins(10)})
		handle("multi-"+dst.name, &bank.MsgMultiSend{Inputs: []bank.Input{{Address: sender, Coins: coins(25)}}, Outputs: []bank.Output{{Address: other, Coins: coins(15)}, {Address: dst.to, Coins: coins(10)}}})
	}
	handle("blocked-before-debit", &bank.MsgSend{FromAddress: sender, ToAddress: gov, Amount: coins(101)})
	handle("multi-before-debit", &bank.MsgMultiSend{Inputs: []bank.Input{{Address: sender, Coins: coins(101)}}, Outputs: []bank.Output{{Address: gov, Coins: coins(101)}}})
	enc := json.NewEncoder(os.Stdout)
	enc.SetIndent("", "  ")
	must(enc.Encode(f))
}
