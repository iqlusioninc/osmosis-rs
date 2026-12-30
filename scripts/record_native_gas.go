// Run against the pinned Osmosis v33.0.0 module.
package main

import (
	"bytes"
	"encoding/hex"
	"encoding/json"
	"flag"
	"fmt"
	"os"
	"time"

	storetypes "cosmossdk.io/store/types"
	tmproto "github.com/cometbft/cometbft/proto/tendermint/types"
	sdk "github.com/cosmos/cosmos-sdk/types"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"
	banktest "github.com/cosmos/cosmos-sdk/x/bank/testutil"
	"github.com/osmosis-labs/osmosis/osmomath"
	"github.com/osmosis-labs/osmosis/v33/app"
	clmodel "github.com/osmosis-labs/osmosis/v33/x/concentrated-liquidity/model"
	cltypes "github.com/osmosis-labs/osmosis/v33/x/concentrated-liquidity/types"
	pm "github.com/osmosis-labs/osmosis/v33/x/poolmanager"
	pmtypes "github.com/osmosis-labs/osmosis/v33/x/poolmanager/types"
	protorevtypes "github.com/osmosis-labs/osmosis/v33/x/protorev/types"
)

type rows map[string]string

type receipt struct {
	Height    int64                 `json:"height"`
	Time      string                `json:"time"`
	Sender    string                `json:"sender"`
	Msg       string                `json:"msg"`
	TypeURL   string                `json:"type_url"`
	Before    rows                  `json:"before"`
	Final     rows                  `json:"final"`
	MsgGas    uint64                `json:"message_gas"`
	PostGas   uint64                `json:"gas_used"`
	AmountOut string                `json:"amount_out"`
	Route     []protorevtypes.Trade `json:"transient_route"`
}

func must(err error) {
	if err != nil {
		panic(err)
	}
}

func coins(denom0, denom1 string, amount int64) sdk.Coins {
	return sdk.NewCoins(sdk.NewInt64Coin(denom0, amount), sdk.NewInt64Coin(denom1, amount))
}

func addPool(a *app.OsmosisApp, ctx sdk.Context, owner sdk.AccAddress, denom0, denom1 string) cltypes.ConcentratedPoolExtension {
	creator := a.AccountKeeper.GetModuleAddress(pmtypes.ModuleName)
	create := clmodel.NewMsgCreateConcentratedPool(creator, denom0, denom1, 100, osmomath.MustNewDecFromStr("0.003"))
	pool, err := a.PoolManagerKeeper.CreateConcentratedPoolAsPoolManager(ctx, create)
	must(err)
	funds := coins(denom0, denom1, 10_000_000_000)
	must(banktest.FundAccount(ctx, a.BankKeeper, owner, funds))
	_, err = a.ConcentratedLiquidityKeeper.CreateFullRangePosition(ctx, pool.GetId(), owner, funds)
	must(err)
	result, err := a.ConcentratedLiquidityKeeper.GetConcentratedPoolById(ctx, pool.GetId())
	must(err)
	return result
}

// A selection contains only the exact read keys needed by a swap or its
// post-handler. Tick and incentive ranges are complete for the test pools.
type selection struct {
	exact  map[string][][]byte
	prefix map[string][][]byte
}

func newSelection() *selection {
	return &selection{exact: make(map[string][][]byte), prefix: make(map[string][][]byte)}
}

func (s *selection) add(store, key string) {
	s.exact[store] = append(s.exact[store], []byte(key))
}

func (s *selection) addPrefix(store string, prefix []byte) {
	s.prefix[store] = append(s.prefix[store], prefix)
}

func (s *selection) state(a *app.OsmosisApp, ctx sdk.Context) rows {
	ctx = ctx.WithGasMeter(storetypes.NewInfiniteGasMeter())
	out := make(rows)
	for module, keys := range s.exact {
		kv := ctx.KVStore(a.GetKey(module))
		for _, key := range keys {
			if value := kv.Get(key); value != nil {
				out[fmt.Sprintf("%s/%x", module, key)] = hex.EncodeToString(value)
			}
		}
	}
	for module, prefixes := range s.prefix {
		kv := ctx.KVStore(a.GetKey(module))
		for _, prefix := range prefixes {
			it := storetypes.KVStorePrefixIterator(kv, prefix)
			for ; it.Valid(); it.Next() {
				out[fmt.Sprintf("%s/%x", module, it.Key())] = hex.EncodeToString(it.Value())
			}
			must(it.Close())
		}
	}
	return out
}

func keys(sender sdk.AccAddress, pools []cltypes.ConcentratedPoolExtension) *selection {
	s := newSelection()
	for _, key := range []string{
		"poolmanager/DefaultTakerFee",
		"poolmanager/ReducedTakerFeeByWhitelist",
		"smartaccount/IsSmartAccountActive",
	} {
		s.add("params", key)
	}
	s.add("staking", "\x51")
	s.add("bank", "\x05")
	s.add("acc", "\x02")
	s.add("protorev", "\x02\x02uosmo|uatom")
	s.add("protorev", "\x02\x02uosmo|uusdc")
	const cl = "concentratedliquidity"
	s.add(cl, "\x15")
	s.add(cl, "\x16")

	addresses := []sdk.AccAddress{sender, authtypes.NewModuleAddress("taker_fee_collector")}
	for _, pool := range pools {
		id := pool.GetId()
		addresses = append(addresses, pool.GetAddress(), pool.GetSpreadRewardsAddress(), pool.GetIncentivesAddress())
		s.add("poolmanager", string(pmtypes.FormatModuleRouteKey(id)))
		s.add("poolmanager", fmt.Sprintf("\x03|%d|", id))
		s.add(cl, string(cltypes.KeyPool(id)))
		s.add(cl, "accum||acc||"+cltypes.KeySpreadRewardPoolAccumulator(id))
		for uptime := range cltypes.SupportedUptimes {
			s.add(cl, "accum||acc||"+cltypes.KeyUptimeAccumulator(id, uint64(uptime)))
		}
		s.addPrefix(cl, cltypes.KeyTickPrefixByPoolId(id))
		s.addPrefix(cl, cltypes.KeyPoolIncentiveRecords(id))
	}
	for _, address := range addresses {
		s.add("acc", string(append([]byte{0x01}, address...)))
		s.addPrefix("bank", append([]byte{0x02, byte(len(address))}, address...))
	}
	for _, denom := range []string{"uosmo", "uatom", "uusdc"} {
		s.add(cl, "\x13"+denom)
		s.add("bank", "\x04"+denom)
		// Capture reverse indexes, including their empty values, so
		// the fixture compares every bank write made by the swap.
		s.addPrefix("bank", []byte("\x03"+denom+"\x00"))
	}
	return s
}

func delta(before, after rows) rows {
	out := make(rows)
	for key, value := range after {
		if old, ok := before[key]; !ok || old != value {
			out[key] = value
		}
	}
	for key := range before {
		if _, ok := after[key]; !ok {
			out[key] = "-"
		}
	}
	return out
}

func main() {
	home := flag.String("app-home", "", "local scratch app home")
	reverse := flag.Bool("reverse", false, "swap uusdc through uatom into uosmo and price the last pool from itself")
	flag.Parse()
	if *home == "" {
		panic("provide --app-home")
	}
	a := app.SetupWithCustomHome(false, *home)
	defer a.Close()
	const height = 42
	at := time.Unix(1750000000, 123456789).UTC()
	head := tmproto.Header{Height: height, Time: at, ChainID: "osmosis-1"}
	ctx := a.NewContextLegacy(false, head).WithGasMeter(storetypes.NewInfiniteGasMeter())
	sender := sdk.AccAddress(bytes.Repeat([]byte{0x11}, 20))
	owner := sdk.AccAddress(bytes.Repeat([]byte{0x22}, 20))

	staking, err := a.StakingKeeper.GetParams(ctx)
	must(err)
	staking.BondDenom = "uosmo"
	must(a.StakingKeeper.SetParams(ctx, staking))

	pools := []cltypes.ConcentratedPoolExtension{
		addPool(a, ctx, owner, "uosmo", "uatom"),
		addPool(a, ctx, owner, "uatom", "uusdc"),
	}
	first, second := pools[0].GetId(), pools[1].GetId()
	inputDenom := "uosmo"
	routes := []pmtypes.SwapAmountInRoute{
		{PoolId: first, TokenOutDenom: "uatom"},
		{PoolId: second, TokenOutDenom: "uusdc"},
	}
	if *reverse {
		inputDenom = "uusdc"
		routes = []pmtypes.SwapAmountInRoute{
			{PoolId: second, TokenOutDenom: "uatom"},
			{PoolId: first, TokenOutDenom: "uosmo"},
		}
		// The first hop uses a separate concentrated reference. The
		// final hop prices its uatom input from its own updated pool.
		reference := addPool(a, ctx, owner, "uosmo", "uusdc")
		pools = append(pools, reference)
		a.ProtoRevKeeper.SetPoolForDenomPair(ctx, "uosmo", "uusdc", reference.GetId())
	}
	// Existing pools already have fee recipients. Provision those accounts
	// outside the measured message, which only pays existing recipients.
	a.AccountKeeper.GetModuleAccount(ctx, "taker_fee_collector")
	for _, pool := range pools {
		address := pool.GetSpreadRewardsAddress()
		if !a.AccountKeeper.HasAccount(ctx, address) {
			a.AccountKeeper.SetAccount(ctx, a.AccountKeeper.NewAccountWithAddress(ctx, address))
		}
	}
	a.ProtoRevKeeper.SetPoolForDenomPair(ctx, "uosmo", "uatom", first)
	a.ProtoRevKeeper.SetProtoRevEnabled(ctx, false)
	must(banktest.FundAccount(ctx, a.BankKeeper, sender, sdk.NewCoins(sdk.NewInt64Coin(inputDenom, 10_000_000))))
	a.ProtoRevKeeper.DeleteSwapsToBackrun(ctx)

	msg := &pmtypes.MsgSwapExactAmountIn{
		Sender:            sender.String(),
		Routes:            routes,
		TokenIn:           sdk.NewInt64Coin(inputDenom, 1_000_000),
		TokenOutMinAmount: osmomath.NewInt(1),
	}
	msgBytes, err := msg.Marshal()
	must(err)
	selection := keys(sender, pools)
	before := selection.state(a, ctx)
	a.PoolManagerKeeper.ResetCaches()

	// Measure the real message server and classic no-authenticator
	// post-handler on the same SDK transaction meter.
	runCtx, _ := ctx.CacheContext()
	runCtx = runCtx.WithGasMeter(storetypes.NewGasMeter(10_000_000)).WithExecMode(sdk.ExecModeFinalize)
	res, err := pm.NewMsgServerImpl(a.PoolManagerKeeper).SwapExactAmountIn(runCtx, msg)
	must(err)
	msgGas := runCtx.GasMeter().GasConsumed()
	route, err := a.ProtoRevKeeper.GetSwapsToBackrun(runCtx.WithGasMeter(storetypes.NewInfiniteGasMeter()))
	must(err)
	if len(route.Trades) != len(msg.Routes) {
		panic("missing observed multi-hop transient route")
	}
	encoding := app.MakeEncodingConfig()
	tx := encoding.TxConfig.NewTxBuilder()
	must(tx.SetMsgs(msg))
	post := app.NewPostHandler(a.AppCodec(), a.ProtoRevKeeper, a.SmartAccountKeeper, a.AccountKeeper, encoding.TxConfig.SignModeHandler())
	_, err = post(runCtx.WithEventManager(sdk.NewEventManager()), tx.GetTx(), false, true)
	must(err)
	postGas := runCtx.GasMeter().GasConsumed()

	final := delta(before, selection.state(a, runCtx))
	if *reverse {
		self := fmt.Sprintf("concentratedliquidity/%x", cltypes.KeyPool(first))
		if before[self] == "" || final[self] == "" || len(before[self]) == len(final[self]) {
			panic("self-reference did not change the encoded pool length")
		}
		for _, id := range []uint64{first, second} {
			key := fmt.Sprintf("poolmanager/%x", fmt.Sprintf("\x03|%d|", id))
			if final[key] == "" {
				panic("missing reverse route volume write")
			}
		}
	}

	fixture := receipt{
		Height: height, Time: at.Format(time.RFC3339Nano), Sender: sender.String(),
		Msg: hex.EncodeToString(msgBytes), TypeURL: sdk.MsgTypeURL(msg),
		Before: before, Final: final,
		MsgGas: msgGas, PostGas: postGas, AmountOut: res.TokenOutAmount.String(),
		Route: route.Trades,
	}
	encoder := json.NewEncoder(os.Stdout)
	encoder.SetIndent("", "  ")
	must(encoder.Encode(fixture))
}
