// Emit the v33 protobuf messages and the sorted legacy Amino JSON they sign.
// Run this file from the Osmosis v33.0.0 Go module.
package main

import (
	"context"
	"encoding/json"
	"fmt"

	"cosmossdk.io/math"
	"github.com/cosmos/cosmos-sdk/codec"
	"github.com/cosmos/cosmos-sdk/codec/testutil"
	sdk "github.com/cosmos/cosmos-sdk/types"
	signing "github.com/cosmos/cosmos-sdk/types/tx/signing"
	authsigning "github.com/cosmos/cosmos-sdk/x/auth/signing"
	"github.com/cosmos/cosmos-sdk/x/auth/tx"
	gov "github.com/cosmos/cosmos-sdk/x/gov/types/v1"
	legacygov "github.com/cosmos/cosmos-sdk/x/gov/types/v1beta1"
	staking "github.com/cosmos/cosmos-sdk/x/staking/types"
	"github.com/cosmos/gogoproto/proto"
	client "github.com/cosmos/ibc-go/v8/modules/core/02-client/types"
	cl "github.com/osmosis-labs/osmosis/v33/x/concentrated-liquidity/types"
	gamm "github.com/osmosis-labs/osmosis/v33/x/gamm/types"
	pm "github.com/osmosis-labs/osmosis/v33/x/poolmanager/types"
	pref "github.com/osmosis-labs/osmosis/v33/x/valset-pref/types"
)

func main() {
	// Mirror app/params.MakeEncodingConfig. The legacy Amino sign mode
	// uses the protobuf descriptors and can differ from LegacyAmino JSON.
	registry := testutil.CodecOptions{AccAddressPrefix: "osmo", ValAddressPrefix: "osmovaloper"}.NewInterfaceRegistry()
	client.RegisterInterfaces(registry)
	gov.RegisterInterfaces(registry)
	legacygov.RegisterInterfaces(registry)
	staking.RegisterInterfaces(registry)
	gamm.RegisterInterfaces(registry)
	pm.RegisterInterfaces(registry)
	cl.RegisterInterfaces(registry)
	pref.RegisterInterfaces(registry)
	cfg := tx.NewTxConfig(codec.NewProtoCodec(registry), tx.DefaultSignModes)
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
	shares, ok := math.NewIntFromString("18065961821079114028911")
	if !ok {
		panic("bad join shares")
	}
	inputs := sdk.NewCoins(
		sdk.NewInt64Coin("ibc/447A0DCE83691056289503DDAB8EB08E52E167A73629F2ACC59F056B92F51CE8", 2333642497170075002),
		sdk.NewInt64Coin("ibc/D189335C6E4A68B513C10AB227BF1C1D38C746766278BA3EEB4FB14124F1D858", 3827725),
	)
	exiting, ok := math.NewIntFromString("377819634325086715855")
	if !ok {
		panic("bad exit shares")
	}
	minimums := sdk.NewCoins(
		sdk.NewInt64Coin("factory/osmo10n8rv8npx870l69248hnp6djy6pll2yuzzn9x8/BADKID", 77642886932),
		sdk.NewInt64Coin("uosmo", 507796),
	)
	recovery := &client.MsgRecoverClient{
		SubjectClientId: "07-tendermint-3681", SubstituteClientId: "07-tendermint-3782",
		Signer: "osmo10d07y265gmmuvt4z0w9aw880jnsr700jjeq4qp",
	}
	submit, err := gov.NewMsgSubmitProposal([]sdk.Msg{recovery}, sdk.NewCoins(input), sender, "proposal&text", "title", "summary", false)
	if err != nil {
		panic(err)
	}
	for _, msg := range []proto.Message{
		&staking.MsgBeginRedelegate{DelegatorAddress: "osmo1cy5v3kw9wgul7kj3008tf37aat8q7s3mhqc3cl", ValidatorSrcAddress: "osmovaloper1clpqr4nrk4khgkxj78fcwwh6dl3uw4ep88n0y4", ValidatorDstAddress: "osmovaloper130r77dtdgz3yjyyskhrr3j2c90aqezugkhr3rs", Amount: sdk.NewInt64Coin("uosmo", 3354043)},
		&staking.MsgUndelegate{DelegatorAddress: "osmo1uq4emt355r7km40q89x3rhsfh3z6gclv57rnf4", ValidatorAddress: "osmovaloper12rzd5qr2wmpseypvkjl0spusts0eruw2g35lkn", Amount: sdk.NewInt64Coin("uosmo", 179796874)},
		&gamm.MsgExitPool{Sender: "osmo1f2du6mkmjz2tex2a964yp5u8zjt7watjwfl0wh", PoolId: 1470, ShareInAmount: exiting, TokenOutMins: minimums},
		&gamm.MsgExitPool{Sender: sender, PoolId: 9007199254740993, ShareInAmount: exiting},
		&gamm.MsgJoinPool{Sender: "osmo1cw44ucscven38knc79vjgrhj20ymqkxnf5t7nw", PoolId: 976, ShareOutAmount: shares, TokenInMaxs: inputs},
		&gamm.MsgJoinPool{Sender: sender, PoolId: 9007199254740993, ShareOutAmount: shares},
		&gamm.MsgJoinSwapExternAmountIn{Sender: sender, PoolId: 9007199254740993, TokenIn: input, ShareOutMinAmount: shares},
		&gamm.MsgSwapExactAmountIn{Sender: sender, Routes: stepsIn, TokenIn: input, TokenOutMinAmount: minimum},
		&pm.MsgSwapExactAmountIn{Sender: sender, Routes: stepsIn, TokenIn: input, TokenOutMinAmount: minimum},
		&gamm.MsgSwapExactAmountOut{Sender: sender, Routes: stepsOut, TokenOut: output, TokenInMaxAmount: cap},
		&pm.MsgSwapExactAmountOut{Sender: sender, Routes: stepsOut, TokenOut: output, TokenInMaxAmount: cap},
		&pm.MsgSplitRouteSwapExactAmountIn{Sender: sender, Routes: pathsIn, TokenInDenom: input.Denom, TokenOutMinAmount: minimum},
		&pm.MsgSplitRouteSwapExactAmountOut{Sender: sender, Routes: pathsOut, TokenOutDenom: output.Denom, TokenInMaxAmount: cap},
		&cl.MsgWithdrawPosition{Sender: sender, PositionId: 15545153, LiquidityAmount: math.LegacyMustNewDecFromStr("199645509594559.299129470850801410")},
		&cl.MsgWithdrawPosition{Sender: sender, PositionId: 9007199254740993, LiquidityAmount: math.LegacyNewDec(5)},
		&cl.MsgWithdrawPosition{Sender: "osmo1sftalsx2jnnpn6az2zm989x68haenu49myd0g2", PositionId: 15546072, LiquidityAmount: math.LegacyMustNewDecFromStr("2031501294.112636287704667005")},
		&cl.MsgCreatePosition{Sender: "osmo1sftalsx2jnnpn6az2zm989x68haenu49myd0g2", PoolId: 3499, LowerTick: -16796000, UpperTick: -16607000, TokensProvided: sdk.NewCoins(sdk.NewInt64Coin("uosmo", 128392494), sdk.NewInt64Coin("factory/osmo147h5x9pcj7lm0cttlaefx6sqq5vdfnmwfcqxkmjd7exqm9gc7grqhr75m0/alloyed/allUSDC", 6950000)), TokenMinAmount0: math.NewInt(121972869), TokenMinAmount1: math.NewInt(6602500)},
		&cl.MsgCreatePosition{Sender: sender, PoolId: 9007199254740993, LowerTick: 0, UpperTick: 100, TokensProvided: sdk.NewCoins(input), TokenMinAmount0: minimum, TokenMinAmount1: math.ZeroInt()},
		&cl.MsgAddToPosition{Sender: sender, PositionId: 15545153, Amount0: cap, Amount1: math.NewInt(7), TokenMinAmount0: minimum, TokenMinAmount1: math.ZeroInt()},
		&cl.MsgCollectSpreadRewards{Sender: sender, PositionIds: []uint64{1, 9007199254740993}},
		&pref.MsgSetValidatorSetPreference{Delegator: sender, Preferences: []pref.ValidatorPreference{
			{ValOperAddress: "osmovaloper130r77dtdgz3yjyyskhrr3j2c90aqezugkhr3rs", Weight: math.LegacyOneDec()},
		}},
		&pref.MsgDelegateToValidatorSet{Delegator: sender, Coin: input},
		&gamm.MsgExitSwapShareAmountIn{Sender: sender, PoolId: 679, TokenOutDenom: output.Denom, ShareInAmount: exiting, TokenOutMinAmount: minimum},
		&gov.MsgVote{Voter: sender, ProposalId: 9007199254740993, Option: gov.OptionYes, Metadata: "a<&b"},
		&legacygov.MsgVote{Voter: sender, ProposalId: 1074, Option: legacygov.OptionAbstain},
		&gov.MsgVoteWeighted{Voter: sender, ProposalId: 1, Metadata: "a&b", Options: []*gov.WeightedVoteOption{
			{Option: gov.OptionYes, Weight: "0.50"}, {Option: gov.OptionNo, Weight: "0.500"},
		}},
		&legacygov.MsgVoteWeighted{Voter: sender, ProposalId: 1, Options: []legacygov.WeightedVoteOption{
			{Option: legacygov.OptionYes, Weight: math.LegacyOneDec()},
		}},
		&gov.MsgVoteWeighted{Voter: sender},
		&legacygov.MsgVoteWeighted{Voter: sender},
		&gov.MsgDeposit{ProposalId: 1074, Depositor: sender, Amount: sdk.NewCoins(input, output)},
		&legacygov.MsgDeposit{ProposalId: 1074, Depositor: sender, Amount: sdk.NewCoins(input)},
		&gov.MsgDeposit{Depositor: sender},
		&legacygov.MsgDeposit{Depositor: sender},
		submit,
		&gov.MsgSubmitProposal{Proposer: sender, Metadata: "metadata", Title: "title", Summary: "<summary>", Expedited: true},
		&gov.MsgSubmitProposal{Proposer: sender},
	} {
		wire, err := proto.Marshal(msg)
		if err != nil {
			panic(err)
		}
		builder := cfg.NewTxBuilder()
		if err := builder.SetMsgs(msg); err != nil {
			panic(err)
		}
		address := sender
		switch position := msg.(type) {
		case *staking.MsgBeginRedelegate:
			address = position.DelegatorAddress
		case *staking.MsgUndelegate:
			address = position.DelegatorAddress
		case *gamm.MsgExitPool:
			address = position.Sender
		case *gamm.MsgJoinPool:
			address = position.Sender
		case *cl.MsgWithdrawPosition:
			address = position.Sender
		case *cl.MsgCreatePosition:
			address = position.Sender
		}
		doc, err := authsigning.GetSignBytesAdapter(context.Background(), cfg.SignModeHandler(), signing.SignMode_SIGN_MODE_LEGACY_AMINO_JSON, authsigning.SignerData{Address: address, ChainID: "osmosis-1"}, builder.GetTx())
		if err != nil {
			panic(err)
		}
		var fields struct {
			Messages []json.RawMessage `json:"msgs"`
		}
		if err := json.Unmarshal(doc, &fields); err != nil {
			panic(err)
		}
		if len(fields.Messages) != 1 {
			panic("expected one signed message")
		}
		formatted := fields.Messages[0]
		fmt.Printf("/%s\t%x\t%s\n", proto.MessageName(msg), wire, formatted)
	}
}
