package main

import (
	cmtproto "github.com/cometbft/cometbft/proto/tendermint/types"
	"github.com/cosmos/cosmos-sdk/crypto/keys/secp256k1"
	sdk "github.com/cosmos/cosmos-sdk/types"
	banktest "github.com/cosmos/cosmos-sdk/x/bank/testutil"
	"github.com/osmosis-labs/osmosis/osmomath"
	osmo "github.com/osmosis-labs/osmosis/v33/app"
	clmodel "github.com/osmosis-labs/osmosis/v33/x/concentrated-liquidity/model"
	pm "github.com/osmosis-labs/osmosis/v33/x/poolmanager/types"
)

const (
	atomDenom = "uatom"
	usdcDenom = "uusdc"
)

// Seed through the same keepers as the native swap gas fixture.
func setupPools(app *osmo.OsmosisApp, header cmtproto.Header) []uint64 {
	ctx := app.NewContextLegacy(false, header)
	owner := sdk.AccAddress(secp256k1.GenPrivKey().PubKey().Address())
	creator := app.AccountKeeper.GetModuleAddress(pm.ModuleName)
	app.AccountKeeper.GetModuleAccount(ctx, "taker_fee_collector")

	pairs := [][2]string{{denom, atomDenom}, {atomDenom, usdcDenom}}
	pools := make([]uint64, 0, len(pairs))
	for _, pair := range pairs {
		create := clmodel.NewMsgCreateConcentratedPool(creator, pair[0], pair[1], 100,
			osmomath.MustNewDecFromStr("0.003"))
		pool := must(app.PoolManagerKeeper.CreateConcentratedPoolAsPoolManager(ctx, create))
		funds := sdk.NewCoins(sdk.NewInt64Coin(pair[0], 10_000_000_000),
			sdk.NewInt64Coin(pair[1], 10_000_000_000))
		check(banktest.FundAccount(ctx, app.BankKeeper, owner, funds))
		must(app.ConcentratedLiquidityKeeper.CreateFullRangePosition(ctx, pool.GetId(), owner, funds))

		concentrated := must(app.ConcentratedLiquidityKeeper.GetConcentratedPoolById(ctx, pool.GetId()))
		spread := concentrated.GetSpreadRewardsAddress()
		if !app.AccountKeeper.HasAccount(ctx, spread) {
			app.AccountKeeper.SetAccount(ctx, app.AccountKeeper.NewAccountWithAddress(ctx, spread))
		}
		pools = append(pools, pool.GetId())
	}
	app.ProtoRevKeeper.SetPoolForDenomPair(ctx, denom, atomDenom, pools[0])
	app.ProtoRevKeeper.SetProtoRevEnabled(ctx, false)
	app.ProtoRevKeeper.DeleteSwapsToBackrun(ctx)
	app.PoolManagerKeeper.ResetCaches()
	return pools
}

func fixtureSwap(sender string, pools []uint64, amount int64, reverse bool) sdk.Msg {
	if len(pools) != 2 || pools[0] == 0 || pools[1] == 0 || pools[0] == pools[1] {
		fail("swap requires a fixture initialized with -pools")
	}
	msg := &pm.MsgSwapExactAmountIn{
		Sender: sender,
		Routes: []pm.SwapAmountInRoute{
			{PoolId: pools[0], TokenOutDenom: atomDenom},
			{PoolId: pools[1], TokenOutDenom: usdcDenom},
		},
		TokenIn:           sdk.NewInt64Coin(denom, amount),
		TokenOutMinAmount: osmomath.NewInt(1),
	}
	if reverse {
		msg.Routes[0].PoolId = pools[1]
		msg.Routes[1] = pm.SwapAmountInRoute{PoolId: pools[0], TokenOutDenom: denom}
		msg.TokenIn = sdk.NewInt64Coin(usdcDenom, amount)
	}
	return msg
}
