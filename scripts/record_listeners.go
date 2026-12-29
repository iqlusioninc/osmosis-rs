// Run this file from the Osmosis v33.0.0 Go module. Use the actual bank
// and tokenfactory keepers. Replace only Wasm Sudo with a listener that
// records the exact input, child gas limit, writes, events and errors.
package main

import (
	"encoding/json"
	"errors"
	"os"
	"strings"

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
	banktypes "github.com/cosmos/cosmos-sdk/x/bank/types"
	paramtypes "github.com/cosmos/cosmos-sdk/x/params/types"
	factory "github.com/osmosis-labs/osmosis/v33/x/tokenfactory/keeper"
	types "github.com/osmosis-labs/osmosis/v33/x/tokenfactory/types"
)

const (
	adapter = "osmo1xzphwrc9aahmq7smwaggukwx5w2w8mmtqf5mk0ky0v6hh75paxsszfnlu5"
	trader  = "osmo1terperqs85x46axyye3k533894m8ute577tnju"
)

type call struct {
	Input string
	Limit uint64
	Error string
}

type outcome struct {
	Name              string
	Calls             []call
	Failed            bool
	Sender, Recipient int64
	Last              string
	Events            []string
}

type listener struct {
	key    *store.KVStoreKey
	result *outcome
}

func (l *listener) Sudo(ctx sdk.Context, contract sdk.AccAddress, msg []byte) ([]byte, error) {
	if contract.String() != adapter {
		panic("unexpected contract")
	}
	item := call{Input: string(msg), Limit: ctx.GasMeter().Limit()}
	blocking := strings.HasPrefix(item.Input, "{\"block_before_send\":")
	if l.result.Name == "missing" && blocking {
		item.Error = "no such contract"
	} else if (l.result.Name == "block" && blocking) || (l.result.Name == "track" && !blocking) {
		item.Error = "listener rejected"
	}
	l.result.Calls = append(l.result.Calls, item)
	ctx.KVStore(l.key).Set([]byte("k"), msg)
	ctx.EventManager().EmitEvent(sdk.NewEvent("listener"))
	if item.Error != "" {
		return nil, errors.New(item.Error)
	}
	return nil, nil
}

func main() {
	sdk.GetConfig().SetBech32PrefixForAccount("osmo", "osmopub")
	keys := store.NewKVStoreKeys("acc", "bank", "tokenfactory", "params", "wasm")
	ctx := testutil.DefaultContextWithKeys(keys, nil, nil)
	reg := codectypes.NewInterfaceRegistry()
	crypto.RegisterInterfaces(reg)
	auth.RegisterInterfaces(reg)
	cdc := codec.NewProtoCodec(reg)
	authority := auth.NewModuleAddress("gov").String()
	ak := authkeeper.NewAccountKeeper(cdc, runtime.NewKVStoreService(keys["acc"]), auth.ProtoBaseAccount, nil, addr.NewBech32Codec("osmo"), "osmo", authority)
	bk := bankkeeper.NewBaseKeeper(cdc, runtime.NewKVStoreService(keys["bank"]), ak, nil, authority, log.NewNopLogger())
	ps := paramtypes.NewSubspace(cdc, codec.NewLegacyAmino(), keys["params"], store.NewTransientStoreKey("transient"), "tokenfactory")
	tf := factory.NewKeeper(keys["tokenfactory"], ps, nil, &ak, &bk, nil)
	stub := &listener{key: keys["wasm"]}
	tf.SetContractKeeper(stub)
	bk.SetHooks(banktypes.NewMultiBankHooks(tf.Hooks()))
	from, to := sdk.MustAccAddressFromBech32(adapter), sdk.MustAccAddressFromBech32(trader)
	for _, account := range []sdk.AccAddress{from, to} {
		ak.SetAccount(ctx, ak.NewAccountWithAddress(ctx, account))
	}
	gen := banktypes.DefaultGenesisState()
	gen.Balances = []banktypes.Balance{{Address: adapter, Coins: sdk.NewCoins(sdk.NewInt64Coin("uout", 5))}}
	bk.InitGenesis(ctx, gen)
	tf.GetDenomPrefixStore(ctx, "uout").Set([]byte(types.BeforeSendHookAddressPrefixKey), []byte(adapter))

	var results []outcome
	for _, name := range []string{"ok", "block", "track", "missing"} {
		branch, _ := ctx.CacheContext()
		r := outcome{Name: name}
		stub.result = &r
		err := bk.SendCoins(branch, from, to, sdk.NewCoins(sdk.NewInt64Coin("uout", 3)))
		r.Failed = err != nil
		if err != nil {
			branch = ctx.WithEventManager(sdk.NewEventManager())
		}
		r.Sender = bk.GetBalance(branch, from, "uout").Amount.Int64()
		r.Recipient = bk.GetBalance(branch, to, "uout").Amount.Int64()
		r.Last = string(branch.KVStore(keys["wasm"]).Get([]byte("k")))
		for _, e := range branch.EventManager().Events() {
			r.Events = append(r.Events, e.Type)
		}
		results = append(results, r)
	}
	out := json.NewEncoder(os.Stdout)
	out.SetIndent("", "  ")
	if err := out.Encode(results); err != nil {
		panic(err)
	}
}
