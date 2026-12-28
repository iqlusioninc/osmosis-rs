// Emit the v33 protobuf messages and the sorted legacy Amino JSON they sign.
// Run this file from the Osmosis v33.0.0 Go module.
package main

import (
	"fmt"

	"cosmossdk.io/math"
	"github.com/cosmos/cosmos-sdk/codec"
	sdk "github.com/cosmos/cosmos-sdk/types"
	"github.com/cosmos/gogoproto/proto"
	cl "github.com/osmosis-labs/osmosis/v33/x/concentrated-liquidity/types"
	gamm "github.com/osmosis-labs/osmosis/v33/x/gamm/types"
	pm "github.com/osmosis-labs/osmosis/v33/x/poolmanager/types"
)

func main() {
	cdc := codec.NewLegacyAmino()
	gamm.RegisterLegacyAminoCodec(cdc)
	pm.RegisterLegacyAminoCodec(cdc)
	cl.RegisterCodec(cdc)
	const sender = "osmo1mc36ksav9622w3taareeeqsqzp348rysk4e507"
	input := sdk.NewInt64Coin("uosmo", 123)
	output := sdk.NewInt64Coin("uatom", 456)
	cap := math.NewInt(9007199254740993)
	minimum := math.NewInt(1)
	stepsIn := []pm.SwapAmountInRoute{{PoolId: 14, TokenOutDenom: "uion"}, {PoolId: 9007199254740993, TokenOutDenom: "uatom"}}
	stepsOut := []pm.SwapAmountOutRoute{{PoolId: 14, TokenInDenom: "uosmo"}, {PoolId: 9007199254740993, TokenInDenom: "uion"}}
	pathsIn := []pm.SwapAmountInSplitRoute{
		{Pools: stepsIn, TokenInAmount: input.Amount},
		{Pools: []pm.SwapAmountInRoute{{PoolId: 736, TokenOutDenom: output.Denom}}, TokenInAmount: math.NewInt(52)},
	}
	pathsOut := []pm.SwapAmountOutSplitRoute{
		{Pools: stepsOut, TokenOutAmount: output.Amount},
		{Pools: []pm.SwapAmountOutRoute{{PoolId: 736, TokenInDenom: input.Denom}}, TokenOutAmount: math.NewInt(59)},
	}
	for _, msg := range []proto.Message{
		&gamm.MsgSwapExactAmountIn{Sender: sender, Routes: stepsIn, TokenIn: input, TokenOutMinAmount: minimum},
		&pm.MsgSwapExactAmountIn{Sender: sender, Routes: stepsIn, TokenIn: input, TokenOutMinAmount: minimum},
		&gamm.MsgSwapExactAmountOut{Sender: sender, Routes: stepsOut, TokenOut: output, TokenInMaxAmount: cap},
		&pm.MsgSwapExactAmountOut{Sender: sender, Routes: stepsOut, TokenOut: output, TokenInMaxAmount: cap},
		&pm.MsgSplitRouteSwapExactAmountIn{Sender: sender, Routes: pathsIn, TokenInDenom: input.Denom, TokenOutMinAmount: minimum},
		&pm.MsgSplitRouteSwapExactAmountOut{Sender: sender, Routes: pathsOut, TokenOutDenom: output.Denom, TokenInMaxAmount: cap},
		&cl.MsgWithdrawPosition{Sender: sender, PositionId: 15545153, LiquidityAmount: math.LegacyMustNewDecFromStr("199645509594559.299129470850801410")},
		&cl.MsgWithdrawPosition{Sender: sender, PositionId: 9007199254740993, LiquidityAmount: math.LegacyNewDec(5)},
	} {
		wire, err := proto.Marshal(msg)
		if err != nil {
			panic(err)
		}
		formatted := sdk.MustSortJSON(cdc.MustMarshalJSON(msg))
		fmt.Printf("/%s\t%x\t%s\n", proto.MessageName(msg), wire, formatted)
	}
}
