// Run from the Osmosis v33.0.0 module. Compare the complete staking and
// slashing stores before and after ApplyAndReturnValidatorSetUpdates.
// Capture the single transfer from the staking keeper at the bank boundary.
// Pass "downtime" for the BeginBlock missed-vote and jail cases or
// "unjail" for the slashing message, its gas and validator selection.
// Use "edits" for validator descriptions, commissions and self-bond limits.
// Use "creations" for validator creation, bank and distribution hooks.
// Use "evidence" for the x/evidence BeginBlock and staking updates.
// Use "penalties" for downtime with the distribution and bank keepers.
// Use "governance" for proposal settlement before validator rotation.
// Use "cancel" for the proposal cancellation message and deposit fees.
package main

import (
	"bytes"
	"context"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"time"

	"cosmossdk.io/collections"
	"cosmossdk.io/core/address"
	"cosmossdk.io/core/comet"
	sdkerrors "cosmossdk.io/errors"
	"cosmossdk.io/log"
	"cosmossdk.io/math"
	store "cosmossdk.io/store/types"
	evidencekeeper "cosmossdk.io/x/evidence/keeper"
	evidencetypes "cosmossdk.io/x/evidence/types"
	abci "github.com/cometbft/cometbft/abci/types"
	cmtproto "github.com/cometbft/cometbft/proto/tendermint/types"
	"github.com/cosmos/cosmos-sdk/codec"
	addr "github.com/cosmos/cosmos-sdk/codec/address"
	codectypes "github.com/cosmos/cosmos-sdk/codec/types"
	crypto "github.com/cosmos/cosmos-sdk/crypto/codec"
	"github.com/cosmos/cosmos-sdk/crypto/keys/ed25519"
	"github.com/cosmos/cosmos-sdk/runtime"
	"github.com/cosmos/cosmos-sdk/testutil"
	sdk "github.com/cosmos/cosmos-sdk/types"
	authkeeper "github.com/cosmos/cosmos-sdk/x/auth/keeper"
	auth "github.com/cosmos/cosmos-sdk/x/auth/types"
	bankkeeper "github.com/cosmos/cosmos-sdk/x/bank/keeper"
	banktypes "github.com/cosmos/cosmos-sdk/x/bank/types"
	distkeeper "github.com/cosmos/cosmos-sdk/x/distribution/keeper"
	dist "github.com/cosmos/cosmos-sdk/x/distribution/types"
	"github.com/cosmos/cosmos-sdk/x/gov"
	govkeeper "github.com/cosmos/cosmos-sdk/x/gov/keeper"
	govtypes "github.com/cosmos/cosmos-sdk/x/gov/types"
	govv1 "github.com/cosmos/cosmos-sdk/x/gov/types/v1"
	paramtypes "github.com/cosmos/cosmos-sdk/x/params/types"
	slashkeeper "github.com/cosmos/cosmos-sdk/x/slashing/keeper"
	slashing "github.com/cosmos/cosmos-sdk/x/slashing/types"
	"github.com/cosmos/cosmos-sdk/x/staking/keeper"
	staking "github.com/cosmos/cosmos-sdk/x/staking/types"
	factory "github.com/osmosis-labs/osmosis/v33/x/tokenfactory/keeper"
)

type accounts struct{ staking.AccountKeeper }

func (accounts) AddressCodec() address.Codec { return addr.NewBech32Codec("osmo") }
func (accounts) GetModuleAddress(string) sdk.AccAddress {
	return sdk.AccAddress(bytes.Repeat([]byte{20}, 20))
}

type bank struct {
	staking.BankKeeper
	bonded int64
}

func (b *bank) SendCoinsFromModuleToModule(_ context.Context, from, to string, coins sdk.Coins) error {
	if b.bonded != 0 || len(coins) != 1 || coins[0].Denom != "uosmo" {
		panic("unexpected staking transfer")
	}
	n := coins[0].Amount.Int64()
	switch {
	case from == staking.NotBondedPoolName && to == staking.BondedPoolName:
		b.bonded = n
	case from == staking.BondedPoolName && to == staking.NotBondedPoolName:
		b.bonded = -n
	default:
		panic("unexpected staking pools")
	}
	return nil
}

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

type rotation struct {
	Name    string
	Pending records
	Final   records
	Bonded  int64
}
type fixture struct {
	Parent records
	Cases  []rotation
}

func main() {
	cfg := sdk.GetConfig()
	cfg.SetBech32PrefixForAccount("osmo", "osmopub")
	cfg.SetBech32PrefixForValidator("osmovaloper", "osmovaloperpub")
	cfg.SetBech32PrefixForConsensusNode("osmovalcons", "osmovalconspub")
	if len(os.Args) == 2 && (os.Args[1] == "creations" || os.Args[1] == "evidence" || os.Args[1] == "penalties" || os.Args[1] == "governance" || os.Args[1] == "cancel") {
		creations(os.Args[1])
		return
	}
	keys := store.NewKVStoreKeys("staking", "slashing")
	ctx := testutil.DefaultContextWithKeys(keys, nil, nil).WithBlockHeight(42).WithBlockTime(time.Unix(1750000000, 123456789).UTC())
	registry := codectypes.NewInterfaceRegistry()
	crypto.RegisterInterfaces(registry)
	cdc := codec.NewProtoCodec(registry)
	authority := accounts{}.GetModuleAddress("").String()
	pools := &bank{}
	k := keeper.NewKeeper(cdc, runtime.NewKVStoreService(keys["staking"]), accounts{}, pools, authority, addr.NewBech32Codec("osmovaloper"), addr.NewBech32Codec("osmovalcons"))
	sk := slashkeeper.NewKeeper(cdc, codec.NewLegacyAmino(), runtime.NewKVStoreService(keys["slashing"]), k, authority)
	k.SetHooks(sk.Hooks())
	params := staking.DefaultParams()
	params.MaxValidators = 2
	params.BondDenom = "uosmo"
	params.UnbondingTime = 4 * time.Hour
	must(k.SetParams(ctx, params))
	var validators []staking.Validator
	var queued []string
	end := ctx.BlockTime().Add(2 * time.Hour)
	// Two active operators, one rejoining and one unbonded candidate,
	// and a second queued operator tied on power with the unbonded one.
	for i, n := range []int64{9000003, 8000002, 7000009, 6000004, 6000100} {
		op := sdk.ValAddress(bytes.Repeat([]byte{byte(i + 1)}, 20))
		pub := &ed25519.PubKey{Key: bytes.Repeat([]byte{byte(10 + i)}, 32)}
		pk, err := codectypes.NewAnyWithValue(pub)
		must(err)
		v := staking.Validator{OperatorAddress: op.String(), ConsensusPubkey: pk, Status: staking.Unbonded, MinSelfDelegation: math.NewInt(1), Tokens: math.NewInt(n), DelegatorShares: math.LegacyNewDec(n)}
		switch i {
		case 0, 1:
			v.Status = staking.Bonded
			must(k.SetLastValidatorPower(ctx, op, n/1000000))
		case 2, 4:
			v.Status = staking.Unbonding
			v.UnbondingHeight = 35
			v.UnbondingTime = end
			id, err := k.IncrementUnbondingID(ctx)
			must(err)
			v.UnbondingIds = []uint64{id}
			must(k.SetValidatorByUnbondingID(ctx, v, id))
			queued = append(queued, v.OperatorAddress)
			cons := sdk.ConsAddress(pub.Address())
			info := slashing.NewValidatorSigningInfo(cons, 4, time.Unix(0, 0).UTC(), false, 3)
			info.IndexOffset = 17
			must(sk.SetValidatorSigningInfo(ctx, cons, info))
		}
		must(k.SetValidator(ctx, v))
		must(k.SetValidatorByPowerIndex(ctx, v))
		validators = append(validators, v)
	}
	must(k.SetUnbondingValidatorsQueue(ctx, end, 35, queued))
	must(k.SetLastTotalPower(ctx, math.NewInt(17)))
	if len(os.Args) == 2 && os.Args[1] == "edits" {
		edits(ctx, keys, k, validators)
		return
	}
	if len(os.Args) == 2 && os.Args[1] == "unjail" {
		unjail(ctx, keys, k, sk, pools, validators)
		return
	}
	if len(os.Args) == 2 && os.Args[1] == "downtime" {
		downtimeVotes(ctx, keys, k, sk, pools, validators)
		return
	}
	result := fixture{Parent: snapshot(ctx, keys)}
	for _, tc := range []struct {
		name   string
		tokens []int64
		jailed bool
	}{
		{"stable", []int64{10000003}, false},
		{"retained_tie", []int64{7000003}, false},
		{"two_departures", []int64{4000001, 5000000}, false},
		{"higher_standby", []int64{9000003, 8000002, 7000009, 10000057}, false},
		{"jail", []int64{9000000}, true},
		{"equal_pools", []int64{7000009}, true},
		{"zero_power", []int64{999999}, false},
	} {
		branch, _ := ctx.CacheContext()
		pools.bonded = 0
		for i, n := range tc.tokens {
			v := validators[i]
			v.Tokens = math.NewInt(n)
			v.DelegatorShares = math.LegacyNewDec(n)
			v.Jailed = tc.jailed
			must(k.SetValidator(branch, v))
		}
		pending := changes(result.Parent, snapshot(branch, keys))
		for i := range tc.tokens {
			v := validators[i]
			must(k.DeleteValidatorByPowerIndex(branch, v))
			op, err := sdk.ValAddressFromBech32(v.OperatorAddress)
			must(err)
			next, err := k.GetValidator(branch, op)
			must(err)
			must(k.SetValidatorByPowerIndex(branch, next))
		}
		_, err := k.ApplyAndReturnValidatorSetUpdates(branch)
		must(err)
		result.Cases = append(result.Cases, rotation{tc.name, pending, changes(result.Parent, snapshot(branch, keys)), pools.bonded})
	}
	output := json.NewEncoder(os.Stdout)
	output.SetIndent("", "  ")
	must(output.Encode(result))
}

// Compare a complete BeginBlock vote update and staking EndBlock on
// zero-fraction downtime. The two validators start with misses in two
// different bitmap chunks. Variants exercise the strict boundaries.
type downtimeCase struct {
	History []string
	Name    string
	Height  int64
	Votes   string
	Before  records
	Final   records
	Bonded  int64
}
type downtimeFixture struct {
	Parent records
	Cases  []downtimeCase
}

func trackedValidators(branch sdk.Context, k *keeper.Keeper) []string {
	historyCtx, _ := branch.CacheContext()
	must(k.TrackHistoricalInfo(historyCtx))
	historical, err := k.GetHistoricalInfo(historyCtx, branch.BlockHeight())
	must(err)
	var records []string
	for i := range historical.Valset {
		b, err := historical.Valset[i].Marshal()
		must(err)
		records = append(records, hex.EncodeToString(b))
	}
	return records
}

func downtimeVotes(ctx sdk.Context, keys map[string]*store.KVStoreKey, k *keeper.Keeper, sk slashkeeper.Keeper, pools *bank, validators []staking.Validator) {
	p := slashing.DefaultParams()
	p.SignedBlocksWindow = 2000
	p.MinSignedPerWindow = math.LegacyMustNewDecFromStr("0.999")
	p.SlashFractionDowntime = math.LegacyZeroDec()
	p.DowntimeJailDuration = 60 * time.Second
	must(sk.SetParams(ctx, p))
	for _, v := range validators {
		must(k.SetValidatorByConsAddr(ctx, v))
	}
	result := downtimeFixture{Parent: snapshot(ctx, keys)}
	for _, tc := range []struct {
		name    string
		height  int64
		initial int64
		votes   string
	}{
		{"minimum_height", 2004, 2, "ms"},
		{"maximum_missed", 2042, 1, "ms"},
		{"single_jail", 2042, 2, "ms"},
		{"double_jail", 2042, 2, "mm"},
		{"unchanged_vote", 2042, 3, "ss"},
		{"replace_miss", 2005, 3, "ss"},
	} {
		branch, _ := ctx.WithBlockHeight(tc.height).CacheContext()
		pools.bonded = 0
		for i := range tc.votes {
			cons, err := validators[i].GetConsAddr()
			must(err)
			info := slashing.NewValidatorSigningInfo(cons, 4, time.Unix(0, 0).UTC(), false, tc.initial)
			info.IndexOffset = 17
			must(sk.SetValidatorSigningInfo(branch, cons, info))
			for _, bit := range []int64{1, 1026, 17}[:tc.initial] {
				must(sk.SetMissedBlockBitmapValue(branch, cons, bit, true))
			}
		}
		before := snapshot(branch, keys)
		for i, vote := range tc.votes {
			cons, err := validators[i].GetConsAddr()
			must(err)
			flag := comet.BlockIDFlagCommit
			if vote == 'm' {
				flag = comet.BlockIDFlagAbsent
			}
			power := validators[i].ConsensusPower(k.PowerReduction(branch))
			must(sk.HandleValidatorSignatureWithParams(branch, p, cons, power, flag))
		}
		// Staking tracks history after slashing and before EndBlock
		// updates the last power index. Isolate the history write so
		// the fixture also retains the original EndBlock comparison.
		records := trackedValidators(branch, k)
		_, err := k.ApplyAndReturnValidatorSetUpdates(branch)
		must(err)
		result.Cases = append(result.Cases, downtimeCase{records, tc.name, tc.height, tc.votes, changes(result.Parent, before), changes(before, snapshot(branch, keys)), pools.bonded})
	}
	output := json.NewEncoder(os.Stdout)
	output.SetIndent("", "  ")
	must(output.Encode(result))
}

// Record the slashing message handler separately from the staking
// selection at the end of the block. Gas covers the handler only.
type unjailCase struct {
	Name    string
	Address string
	Amino   json.RawMessage
	Before  records
	Code    uint32
	Gas     uint64
	Final   records
	Bonded  int64
}
type unjailFixture struct {
	Parent records
	Cases  []unjailCase
}

func unjail(ctx sdk.Context, keys map[string]*store.KVStoreKey, k *keeper.Keeper, sk slashkeeper.Keeper, pools *bank, validators []staking.Validator) {
	amino := codec.NewLegacyAmino()
	slashing.RegisterLegacyAminoCodec(amino)
	server := slashkeeper.NewMsgServerImpl(sk)
	for _, v := range validators {
		must(k.SetValidatorByConsAddr(ctx, v))
	}
	result := unjailFixture{Parent: snapshot(ctx, keys)}
	for _, tc := range []struct {
		name  string
		index int
	}{
		{"expired", 2}, {"exact", 2}, {"early", 2}, {"tombstone", 2}, {"never_bonded", 3},
		{"already_free", 3}, {"below_minimum", 3}, {"no_delegation", 3}, {"no_validator", -1},
		{"fully_undelegated", 2}, {"zero_tokens_with_shares", 2},
	} {
		branch, _ := ctx.CacheContext()
		pools.bonded = 0
		op := sdk.ValAddress(bytes.Repeat([]byte{9}, 20))
		if tc.index >= 0 {
			v := validators[tc.index]
			var err error
			op, err = sdk.ValAddressFromBech32(v.OperatorAddress)
			must(err)
			must(k.DeleteValidatorByPowerIndex(branch, v))
			v.Jailed = tc.name != "already_free"
			if tc.index == 2 {
				// This returning operator displaces an incumbent.
				v.Tokens = math.NewInt(10000010)
				v.DelegatorShares = math.LegacyNewDec(10000010)
				raw, err := v.GetConsAddr()
				must(err)
				cons := sdk.ConsAddress(raw)
				info, err := sk.GetValidatorSigningInfo(branch, cons)
				must(err)
				offset := map[string]time.Duration{"expired": -1, "early": 1, "tombstone": -1}[tc.name]
				info.JailedUntil = branch.BlockTime().Add(offset)
				info.Tombstoned = tc.name == "tombstone"
				must(sk.SetValidatorSigningInfo(branch, cons, info))
			}
			if tc.name == "fully_undelegated" {
				// The last shares were redeemed before the unbonding
				// completion removed the operator record.
				v.Tokens = math.ZeroInt()
				v.DelegatorShares = math.LegacyZeroDec()
			}
			if tc.name == "zero_tokens_with_shares" {
				v.Tokens = math.ZeroInt()
			}
			v.MinSelfDelegation = math.NewInt(10)
			must(k.SetValidator(branch, v))
			must(k.SetValidatorByPowerIndex(branch, v))
			if tc.name != "no_delegation" && tc.name != "fully_undelegated" {
				held := math.LegacyNewDec(10)
				if tc.name == "below_minimum" {
					held = math.LegacyMustNewDecFromStr("9.999999999999999999")
				}
				d := staking.Delegation{DelegatorAddress: sdk.AccAddress(op).String(), ValidatorAddress: op.String(), Shares: held}
				must(k.SetDelegation(branch, d))
			}
		}
		before := snapshot(branch, keys)
		msg := slashing.NewMsgUnjail(op.String())
		encoded, err := amino.MarshalJSON(msg)
		must(err)
		meter := store.NewInfiniteGasMeter()
		_, err = server.Unjail(branch.WithGasMeter(meter), msg)
		_, code, _ := sdkerrors.ABCIInfo(err, false)
		if err != nil && len(changes(before, snapshot(branch, keys))) != 0 {
			panic("unexpected writes on unjail failure")
		}
		_, err = k.ApplyAndReturnValidatorSetUpdates(branch)
		must(err)
		result.Cases = append(result.Cases, unjailCase{tc.name, op.String(), encoded, changes(result.Parent, before), code, meter.GasConsumed(), changes(before, snapshot(branch, keys)), pools.bonded})
	}
	output := json.NewEncoder(os.Stdout)
	output.SetIndent("", "  ")
	must(output.Encode(result))
}

// A non-empty description can accompany either optional custom field.
// Record the keeper's own gas separately from validator selection.
type editResult struct {
	Name    string
	Message string
	Amino   json.RawMessage
	Code    uint32
	Gas     uint64
	Final   records
}

func edits(ctx sdk.Context, keys map[string]*store.KVStoreKey, k *keeper.Keeper, validators []staking.Validator) {
	amino := codec.NewLegacyAmino()
	staking.RegisterLegacyAminoCodec(amino)
	server := keeper.NewMsgServerImpl(k)
	params, err := k.GetParams(ctx)
	must(err)
	params.MinCommissionRate = math.LegacyMustNewDecFromStr("0.04")
	must(k.SetParams(ctx, params))
	for index, v := range validators[:2] {
		v.Description = staking.NewDescription("operator", "identity", "site", "security", "details")
		v.Commission = staking.Commission{
			CommissionRates: staking.CommissionRates{
				Rate: math.LegacyMustNewDecFromStr("0.10"), MaxRate: math.LegacyMustNewDecFromStr("0.90"),
				MaxChangeRate: math.LegacyMustNewDecFromStr("0.70"),
			},
			UpdateTime: ctx.BlockTime().Add(-24*time.Hour + time.Duration(index)),
		}
		must(k.SetValidator(ctx, v))
	}
	result := struct {
		Parent records
		Cases  []editResult
	}{Parent: snapshot(ctx, keys)}
	for _, tc := range []struct{ name, rate, minimum string }{
		{"description", "", ""}, {"minimum", "", "20"}, {"exact_day", "0.8", "2"}, {"early", "0.15", "2"},
		{"decrease", "0.04", ""}, {"floor", "0.039999999999999999", ""}, {"change", "0.800000000000000001", ""},
		{"ceiling", "0.91", ""}, {"invalid", "1.001", ""}, {"no_change", "0.20", "1"},
		{"insufficient", "0.20", "9000004"}, {"zero", "1.1", "0"}, {"empty", "0.20", "2"},
		{"length", "0.20", "2"}, {"absent", "0.20", "2"},
	} {
		branch, _ := ctx.CacheContext()
		desc := staking.NewDescription("new", staking.DoNotModifyDesc, "", "é@example.org", staking.DoNotModifyDesc)
		op := validators[0].OperatorAddress
		switch tc.name {
		case "early":
			op = validators[1].OperatorAddress
		case "absent":
			op = sdk.ValAddress(bytes.Repeat([]byte{9}, 20)).String()
		case "empty":
			desc = staking.Description{}
		case "length":
			desc.Moniker = string(bytes.Repeat([]byte("é"), 36))
		}
		msg := &staking.MsgEditValidator{Description: desc, ValidatorAddress: op}
		if tc.rate != "" {
			r := math.LegacyMustNewDecFromStr(tc.rate)
			msg.CommissionRate = &r
		}
		if tc.minimum != "" {
			n, ok := math.NewIntFromString(tc.minimum)
			if !ok {
				panic("invalid stake")
			}
			msg.MinSelfDelegation = &n
		}
		body, err := msg.Marshal()
		must(err)
		sign, err := amino.MarshalJSON(msg)
		must(err)
		meter := store.NewInfiniteGasMeter()
		_, err = server.EditValidator(branch.WithGasMeter(meter), msg)
		_, code, _ := sdkerrors.ABCIInfo(err, false)
		if err != nil && len(changes(result.Parent, snapshot(branch, keys))) != 0 {
			panic("failed validator edit wrote state")
		}
		_, err = k.ApplyAndReturnValidatorSetUpdates(branch)
		must(err)
		result.Cases = append(result.Cases, editResult{tc.name, hex.EncodeToString(body), sign, code, meter.GasConsumed(), changes(result.Parent, snapshot(branch, keys))})
	}
	output := json.NewEncoder(os.Stdout)
	output.SetIndent("", "  ")
	must(output.Encode(result))
}

// Create the parent with a real self-delegation. Use the v33 bank
// and token factory transfer hooks so gas includes both hook lookups.
func creations(mode string) {
	keys := store.NewKVStoreKeys("acc", "bank", "staking", "slashing", "distribution", "tokenfactory", "params", "evidence", "consensus")
	if mode == "governance" || mode == "cancel" {
		keys["gov"] = store.NewKVStoreKey("gov")
	}
	ctx := testutil.DefaultContextWithKeys(keys, nil, nil).WithBlockHeight(41).WithBlockTime(time.Unix(1749999999, 123456789).UTC())
	ctx = ctx.WithConsensusParams(cmtproto.ConsensusParams{Validator: &cmtproto.ValidatorParams{PubKeyTypes: []string{"ed25519"}}})
	registry := codectypes.NewInterfaceRegistry()
	crypto.RegisterInterfaces(registry)
	auth.RegisterInterfaces(registry)
	evidencetypes.RegisterInterfaces(registry)
	staking.RegisterInterfaces(registry)
	cdc := codec.NewProtoCodec(registry)
	amino := codec.NewLegacyAmino()
	crypto.RegisterCrypto(amino)
	staking.RegisterLegacyAminoCodec(amino)
	authority := auth.NewModuleAddress("gov").String()
	permissions := map[string][]string{
		staking.BondedPoolName: {auth.Staking, auth.Burner}, staking.NotBondedPoolName: {auth.Staking, auth.Burner},
		dist.ModuleName: nil,
	}
	if mode == "governance" || mode == "cancel" {
		permissions["gov"] = []string{auth.Burner}
	}
	ak := authkeeper.NewAccountKeeper(cdc, runtime.NewKVStoreService(keys["acc"]), auth.ProtoBaseAccount, permissions, addr.NewBech32Codec("osmo"), "osmo", authority)
	bk := bankkeeper.NewBaseKeeper(cdc, runtime.NewKVStoreService(keys["bank"]), ak, nil, authority, log.NewNopLogger())
	// Pass the bank keeper by pointer so staking sees the token factory
	// hooks registered after construction, as in app/keepers.
	k := keeper.NewKeeper(cdc, runtime.NewKVStoreService(keys["staking"]), &ak, &bk, authority, addr.NewBech32Codec("osmovaloper"), addr.NewBech32Codec("osmovalcons"))
	sk := slashkeeper.NewKeeper(cdc, amino, runtime.NewKVStoreService(keys["slashing"]), k, authority)
	dk := distkeeper.NewKeeper(cdc, runtime.NewKVStoreService(keys["distribution"]), &ak, &bk, k, auth.FeeCollectorName, authority)
	subspace := paramtypes.NewSubspace(cdc, amino, keys["params"], store.NewTransientStoreKey("transient"), "tokenfactory")
	tf := factory.NewKeeper(keys["tokenfactory"], subspace, permissions, &ak, &bk, &dk)
	bk.SetHooks(banktypes.NewMultiBankHooks(tf.Hooks()))
	k.SetHooks(staking.NewMultiStakingHooks(dk.Hooks(), sk.Hooks()))
	for _, name := range []string{staking.BondedPoolName, staking.NotBondedPoolName, dist.ModuleName} {
		ak.GetModuleAccount(ctx, name)
	}
	gen := banktypes.DefaultGenesisState()
	owner := func(n byte) sdk.AccAddress { return bytes.Repeat([]byte{n}, 20) }
	for _, n := range []byte{1, 2} {
		op := owner(n)
		ak.SetAccount(ctx, ak.NewAccountWithAddress(ctx, op))
		gen.Balances = append(gen.Balances, banktypes.Balance{Address: op.String(), Coins: sdk.NewCoins(sdk.NewInt64Coin("uosmo", 20000000))})
	}
	bk.InitGenesis(ctx, gen)
	must(dk.FeePool.Set(ctx, dist.InitialFeePool()))
	params := staking.DefaultParams()
	params.MaxValidators = 1
	params.BondDenom = "uosmo"
	params.MinCommissionRate = math.LegacyMustNewDecFromStr("0.04")
	params.UnbondingTime = 4 * time.Hour
	must(k.SetParams(ctx, params))
	server := keeper.NewMsgServerImpl(k)
	makeMsg := func(operator, key byte, amount int64) *staking.MsgCreateValidator {
		pk := &ed25519.PubKey{Key: bytes.Repeat([]byte{key}, 32)}
		rates := staking.NewCommissionRates(math.LegacyMustNewDecFromStr("0.7"), math.LegacyOneDec(), math.LegacyMustNewDecFromStr("0.02"))
		msg, err := staking.NewMsgCreateValidator(sdk.ValAddress(owner(operator)).String(), pk, sdk.NewInt64Coin("uosmo", amount), staking.NewDescription("validator", "id", "", "contact@example.org", "é"), rates, math.OneInt())
		must(err)
		return msg
	}
	_, err := server.CreateValidator(ctx, makeMsg(1, 11, 6000001))
	must(err)
	_, err = k.ApplyAndReturnValidatorSetUpdates(ctx)
	must(err)
	ctx = ctx.WithBlockHeight(42).WithBlockTime(ctx.BlockTime().Add(time.Second))
	if mode == "governance" || mode == "cancel" {
		if mode == "cancel" {
			governanceCancellation(ctx, keys, cdc, ak, bk, k, dk)
		} else {
			governanceDeadlines(ctx, keys, cdc, ak, bk, k)
		}
		return
	}
	if mode != "creations" {
		_, err = server.CreateValidator(ctx, makeMsg(2, 12, 1010000))
		must(err)
		_, err = k.ApplyAndReturnValidatorSetUpdates(ctx)
		must(err)
		if mode == "penalties" {
			chargedDowntime(ctx, keys, k, sk)
		} else {
			misbehavior(ctx, keys, cdc, k, sk)
		}
		return
	}
	result := struct {
		Parent records
		Cases  []editResult
	}{Parent: snapshot(ctx, keys)}
	for _, tc := range []struct {
		name   string
		amount int64
	}{
		{"bonded", 7000002}, {"standby", 5000003}, {"tie", 6000004}, {"sub_power", 999999}, {"entire_balance", 20000000},
		{"insufficient", 20000001}, {"below_minimum", 5}, {"floor", 7000001}, {"duplicate_owner", 7000001}, {"duplicate_key", 7000001},
		{"zero", 0}, {"empty", 1}, {"length", 7000001}, {"denom", 2}, {"invalid_rate", 7}, {"change_limit", 7},
	} {
		msg := makeMsg(2, 12, tc.amount)
		switch tc.name {
		case "below_minimum":
			msg.MinSelfDelegation = math.NewInt(6)
		case "floor":
			msg.Commission.Rate = math.LegacyMustNewDecFromStr("0.039999999999999999")
		case "duplicate_owner":
			msg = makeMsg(1, 12, tc.amount)
		case "duplicate_key":
			msg = makeMsg(2, 11, tc.amount)
		case "empty":
			msg.Description = staking.Description{}
		case "length":
			msg.Description.Moniker = string(bytes.Repeat([]byte("é"), 36))
		case "denom":
			msg.Value.Denom = "other"
		case "invalid_rate":
			msg.Commission.MaxRate = math.LegacyMustNewDecFromStr("0.5")
		case "change_limit":
			msg.Commission.MaxChangeRate = math.LegacyMustNewDecFromStr("1.01")
		}
		body, err := msg.Marshal()
		must(err)
		sign, err := amino.MarshalJSON(msg)
		must(err)
		branch, _ := ctx.CacheContext()
		child, commit := branch.CacheContext()
		meter := store.NewInfiniteGasMeter()
		_, err = server.CreateValidator(child.WithGasMeter(meter), msg)
		_, code, _ := sdkerrors.ABCIInfo(err, false)
		if err == nil {
			commit()
		}
		_, err = k.ApplyAndReturnValidatorSetUpdates(branch)
		must(err)
		result.Cases = append(result.Cases, editResult{tc.name, hex.EncodeToString(body), sign, code, meter.GasConsumed(), changes(result.Parent, snapshot(branch, keys))})
	}
	output := json.NewEncoder(os.Stdout)
	output.SetIndent("", "  ")
	must(output.Encode(result))
}

// Supply the same ABCI evidence to the Rust replay and the v33 keeper.
// The real keepers decide eligibility, penalty, tombstone and persistence.
type evidenceBlock struct {
	comet.BlockInfo
	item abci.Misbehavior
}

func (b evidenceBlock) GetCometBlockInfo(context.Context) comet.BlockInfo { return b }
func (b evidenceBlock) GetEvidence() comet.EvidenceList                   { return b }
func (b evidenceBlock) Len() int                                          { return 1 }
func (b evidenceBlock) Get(i int) comet.Evidence {
	if i != 0 {
		panic("unexpected evidence index")
	}
	return b
}
func (b evidenceBlock) Type() comet.MisbehaviorType { return comet.MisbehaviorType(b.item.Type) }
func (b evidenceBlock) Validator() comet.Validator  { return b }
func (b evidenceBlock) Height() int64               { return b.item.Height }
func (b evidenceBlock) Time() time.Time             { return b.item.Time }
func (b evidenceBlock) TotalVotingPower() int64     { return b.item.TotalVotingPower }
func (b evidenceBlock) Address() []byte             { return b.item.Validator.Address }
func (b evidenceBlock) Power() int64                { return b.item.Validator.Power }

type evidenceCase struct {
	RemovedDestination bool `json:",omitempty"`
	History            []string
	Name               string
	Initial            records
	Items              []string
	Begin              records
	Final              records
}

func misbehavior(ctx sdk.Context, keys map[string]*store.KVStoreKey, cdc codec.Codec, k *keeper.Keeper, sk slashkeeper.Keeper) {
	age := cmtproto.ConsensusParams{Evidence: &cmtproto.EvidenceParams{MaxAgeNumBlocks: 10, MaxAgeDuration: 20 * time.Second}}
	ctx = ctx.WithConsensusParams(age)
	encoded, err := age.Marshal()
	must(err)
	ctx.KVStore(keys["consensus"]).Set([]byte("Consensus"), encoded)
	params := slashing.DefaultParams()
	params.SlashFractionDoubleSign = math.LegacyMustNewDecFromStr("0.05")
	params.SlashFractionDowntime = math.LegacyZeroDec()
	must(sk.SetParams(ctx, params))
	owner := sdk.AccAddress(bytes.Repeat([]byte{1}, 20))
	src, dst := sdk.ValAddress(owner), sdk.ValAddress(bytes.Repeat([]byte{2}, 20))
	cons := func(n byte) sdk.ConsAddress {
		return sdk.ConsAddress((&ed25519.PubKey{Key: bytes.Repeat([]byte{n}, 32)}).Address())
	}
	result := struct {
		Parent records
		Cases  []evidenceCase
	}{Parent: snapshot(ctx, keys)}
	now := ctx.BlockTime().Add(12 * time.Second)
	for _, name := range []string{"duplicate_vote", "light_client", "tombstone", "repeat", "ignored", "time_boundary", "block_boundary", "expired", "unbonded", "jailed", "unbonding", "zero", "withdrawal", "early_withdrawal", "outgoing", "outgoing_withdrawal", "bonded_destination", "multiple", "removed_destination"} {
		branch, _ := ctx.CacheContext()
		branch = branch.WithBlockHeight(45).WithBlockTime(ctx.BlockTime().Add(3 * time.Second))
		item := abci.Misbehavior{Type: abci.MisbehaviorType_DUPLICATE_VOTE, Height: 44, Time: now.Add(-10 * time.Second), Validator: abci.Validator{Address: cons(11), Power: 6}, TotalVotingPower: 6}
		switch name {
		case "light_client":
			item.Type = abci.MisbehaviorType_LIGHT_CLIENT_ATTACK
		case "ignored":
			item.Type = abci.MisbehaviorType_UNKNOWN
		case "expired", "time_boundary", "block_boundary":
			item.Time = now.Add(-20*time.Second - time.Nanosecond)
			if name != "block_boundary" {
				item.Height--
			}
			if name == "time_boundary" {
				item.Time = now.Add(-20 * time.Second)
			}
		case "tombstone":
			must(sk.Tombstone(branch, cons(11)))
		case "unbonded":
			item.Validator.Address = cons(12)
		case "jailed", "unbonding":
			must(sk.Jail(branch, cons(11)))
			if name == "unbonding" {
				_, err = k.ApplyAndReturnValidatorSetUpdates(branch)
				must(err)
			}
		case "zero":
			p := params
			p.SlashFractionDoubleSign = math.LegacyZeroDec()
			must(sk.SetParams(branch, p))
		case "withdrawal", "early_withdrawal", "outgoing", "outgoing_withdrawal", "bonded_destination", "multiple", "removed_destination":
			if name == "early_withdrawal" {
				item.Height = 47
			}
			if name == "bonded_destination" {
				p, err := k.GetParams(branch)
				must(err)
				p.MaxValidators = 2
				must(k.SetParams(branch, p))
				_, err = k.ApplyAndReturnValidatorSetUpdates(branch)
				must(err)
			}
			if name == "withdrawal" || name == "early_withdrawal" || name == "multiple" {
				_, _, err = k.Undelegate(branch, owner, src, math.LegacyNewDec(1000011))
				must(err)
			}
			if name != "withdrawal" && name != "early_withdrawal" {
				_, err = k.BeginRedelegation(branch, owner, src, dst, math.LegacyNewDec(1000021))
				must(err)
			}
			if name == "removed_destination" {
				// A full slash consumes the last delegated shares at the
				// unbonded destination after it withdraws its self-delegation.
				p := params
				p.SlashFractionDoubleSign = math.LegacyOneDec()
				must(sk.SetParams(branch, p))
				_, _, err = k.Undelegate(branch, sdk.AccAddress(dst), dst, math.LegacyNewDec(1010000))
				must(err)
				v, err := k.GetValidator(branch, dst)
				must(err)
				if !v.IsUnbonded() || !v.Jailed || !v.DelegatorShares.Equal(math.LegacyNewDec(1000021)) {
					panic("unexpected pre-slash delegation")
				}
			}
			if name == "outgoing_withdrawal" || name == "multiple" {
				_, _, err = k.Undelegate(branch, owner, dst, math.LegacyNewDec(200000))
				must(err)
			}
			_, err = k.ApplyAndReturnValidatorSetUpdates(branch)
			must(err)
		}
		branch = branch.WithBlockHeight(54).WithBlockTime(now)
		before := snapshot(branch, keys)
		tc := evidenceCase{Name: name, Initial: changes(result.Parent, before)}
		items := []abci.Misbehavior{item}
		if name == "repeat" {
			item.Type = abci.MisbehaviorType_LIGHT_CLIENT_ATTACK
			item.Height++
			items = append(items, item)
		}
		for _, m := range items {
			body, err := m.Marshal()
			must(err)
			tc.Items = append(tc.Items, hex.EncodeToString(body))
			ev := evidencekeeper.NewKeeper(cdc, runtime.NewKVStoreService(keys["evidence"]), k, sk, addr.NewBech32Codec("osmo"), evidenceBlock{item: m})
			err = ev.BeginBlocker(branch)
			if name == "removed_destination" {
				// SlashRedelegation reads the destination *after* Unbond.
				// Removal succeeds, then the lookup stops BeginBlock.
				_, lookup := k.GetValidator(branch, dst)
				if !errors.Is(err, staking.ErrNoValidatorFound) || !errors.Is(lookup, staking.ErrNoValidatorFound) {
					panic(fmt.Sprintf("post-unbond lookup: keeper %v, state %v", err, lookup))
				}
				tc.RemovedDestination = true
				continue
			}
			must(err)
		}
		if tc.RemovedDestination {
			tc.Begin, tc.History, tc.Final = records{}, []string{}, records{}
			result.Cases = append(result.Cases, tc)
			continue
		}
		tc.Begin = changes(before, snapshot(branch, keys))
		tc.History = trackedValidators(branch, k)
		_, err = k.ApplyAndReturnValidatorSetUpdates(branch)
		must(err)
		tc.Final = changes(before, snapshot(branch, keys))
		result.Cases = append(result.Cases, tc)
	}
	output := json.NewEncoder(os.Stdout)
	output.SetIndent("", "  ")
	must(output.Encode(result))
}

// Slash from the previous commit's power. Height 52 is included in
// the slash calculation at height 54, while height 51 is too early.
func chargedDowntime(ctx sdk.Context, keys map[string]*store.KVStoreKey, k *keeper.Keeper, sk slashkeeper.Keeper) {
	params := slashing.DefaultParams()
	params.SignedBlocksWindow = 4
	params.MinSignedPerWindow = math.LegacyMustNewDecFromStr("0.5")
	params.SlashFractionDowntime = math.LegacyMustNewDecFromStr("0.05")
	params.DowntimeJailDuration = 61*time.Second + 950*time.Millisecond
	must(sk.SetParams(ctx, params))
	owner := sdk.AccAddress(bytes.Repeat([]byte{1}, 20))
	src, dst := sdk.ValAddress(owner), sdk.ValAddress(bytes.Repeat([]byte{2}, 20))
	address := (&ed25519.PubKey{Key: bytes.Repeat([]byte{11}, 32)}).Address()
	cons := sdk.ConsAddress(address)
	type charge struct {
		Name           string
		Initial, Begin records
		History        []string
		Final          records
	}
	result := struct {
		Parent records
		Cases  []charge
	}{Parent: snapshot(ctx, keys)}
	for _, name := range []string{"bonded", "round_to_zero", "withdrawal", "early_withdrawal", "outgoing", "early_outgoing", "outgoing_withdrawal", "unbonding", "multiple"} {
		branch, _ := ctx.CacheContext()
		height := int64(52)
		if name == "early_withdrawal" || name == "early_outgoing" {
			height--
		}
		branch = branch.WithBlockHeight(height).WithBlockTime(ctx.BlockTime().Add(9 * time.Second))
		if name == "round_to_zero" {
			p := params
			p.SlashFractionDowntime = math.LegacyMustNewDecFromStr("0.000000000000000001")
			must(sk.SetParams(branch, p))
		}
		if name == "withdrawal" || name == "early_withdrawal" || name == "multiple" {
			_, _, err := k.Undelegate(branch, owner, src, math.LegacyNewDec(1000011))
			must(err)
		}
		switch name {
		case "outgoing", "early_outgoing", "outgoing_withdrawal", "unbonding", "multiple":
			shares := int64(1000021)
			if name == "unbonding" {
				shares = 3100021
			}
			_, err := k.BeginRedelegation(branch, owner, src, dst, math.LegacyNewDec(shares))
			must(err)
			if name == "outgoing_withdrawal" || name == "multiple" {
				_, _, err = k.Undelegate(branch, owner, dst, math.LegacyNewDec(20001))
				must(err)
			}
		}
		_, err := k.ApplyAndReturnValidatorSetUpdates(branch)
		must(err)
		branch = branch.WithBlockHeight(54).WithBlockTime(ctx.BlockTime().Add(12 * time.Second))
		info := slashing.NewValidatorSigningInfo(cons, 40, time.Unix(0, 0).UTC(), false, 2)
		info.IndexOffset = 17
		must(sk.SetValidatorSigningInfo(branch, cons, info))
		for _, index := range []int64{0, 1} {
			must(sk.SetMissedBlockBitmapValue(branch, cons, index, true))
		}
		before := snapshot(branch, keys)
		p, err := sk.GetParams(branch)
		must(err)
		must(sk.HandleValidatorSignatureWithParams(branch, p, address, 6, comet.BlockIDFlagAbsent))
		begin := changes(before, snapshot(branch, keys))
		history := trackedValidators(branch, k)
		_, err = k.ApplyAndReturnValidatorSetUpdates(branch)
		must(err)
		result.Cases = append(result.Cases, charge{name, changes(result.Parent, before), begin, history, changes(before, snapshot(branch, keys))})
	}
	output := json.NewEncoder(os.Stdout)
	output.SetIndent("", "  ")
	must(output.Encode(result))
}

// Run the real stake, bank and governance keepers together. Compare net
// writes for each deadline, including the deposit account and total supply.
func governanceDeadlines(ctx sdk.Context, keys map[string]*store.KVStoreKey, cdc codec.Codec,
	ak authkeeper.AccountKeeper, bk bankkeeper.BaseKeeper, k *keeper.Keeper) {
	const id uint64 = 37
	operator := sdk.AccAddress(bytes.Repeat([]byte{1}, 20))
	voter := sdk.AccAddress(bytes.Repeat([]byte{2}, 20))
	authority := ak.GetModuleAccount(ctx, "gov").GetAddress().String()
	g := govkeeper.NewKeeper(cdc, runtime.NewKVStoreService(keys["gov"]), &ak, &bk, k, nil, nil, govtypes.DefaultConfig(), authority)
	_, err := keeper.NewMsgServerImpl(k).Delegate(ctx, staking.NewMsgDelegate(voter.String(), sdk.ValAddress(operator).String(), sdk.NewInt64Coin("uosmo", 3000001)))
	must(err)
	_, err = k.ApplyAndReturnValidatorSetUpdates(ctx)
	must(err)
	result := fixture{Parent: snapshot(ctx, keys)}
	for _, tc := range []struct {
		name       string
		fast, burn bool
		choice     govv1.VoteOption
	}{
		{"expired", false, false, 0},
		{"expired-burn", false, true, 0},
		{"quorum", false, false, 0},
		{"quorum-burn", false, true, 0},
		{"veto", false, true, govv1.OptionNoWithVeto},
		{"veto-refundable", false, false, govv1.OptionNoWithVeto},
		{"regular", false, false, govv1.OptionNo},
		{"abstain", false, false, govv1.OptionAbstain},
		{"extension", true, false, govv1.OptionNo},
		{"extension-veto", true, true, govv1.OptionNoWithVeto},
		{"expedited", true, true, govv1.OptionYes},
	} {
		branch, _ := ctx.CacheContext()
		start := ctx.BlockTime().Add(-30 * time.Minute)
		end := ctx.BlockTime()
		period := time.Hour
		params := govv1.DefaultParams()
		params.Quorum = "0.4"
		params.Threshold = "0.5"
		params.ExpeditedThreshold = "0.667"
		params.VetoThreshold = "0.33"
		params.VotingPeriod = &period
		params.BurnVoteQuorum = tc.burn
		params.BurnProposalDepositPrevote = tc.burn
		params.BurnVoteVeto = tc.burn
		must(g.Params.Set(branch, params))
		p := govv1.Proposal{Id: id, Status: govv1.StatusVotingPeriod, Expedited: tc.fast, VotingStartTime: &start, VotingEndTime: &end}
		queue := g.ActiveProposalsQueue
		if tc.name == "expired" || tc.name == "expired-burn" {
			queue = g.InactiveProposalsQueue
			p.Status = govv1.StatusDepositPeriod
			p.DepositEndTime = &end
			p.VotingStartTime, p.VotingEndTime = nil, nil
		}
		for i, owner := range []sdk.AccAddress{operator, voter} {
			coins := sdk.NewCoins(sdk.NewInt64Coin("uosmo", 17+int64(i)))
			must(bk.SendCoinsFromAccountToModule(branch, owner, "gov", coins))
			must(g.Deposits.Set(branch, collections.Join(id, owner), govv1.NewDeposit(id, owner, coins)))
			p.TotalDeposit = sdk.Coins(p.TotalDeposit).Add(coins...)
		}
		must(g.SetProposal(branch, p))
		must(queue.Set(branch, collections.Join(end, id), id))
		if tc.choice != 0 {
			for i, owner := range []sdk.AccAddress{operator, voter} {
				option := []govv1.VoteOption{govv1.OptionYes, tc.choice}[i]
				v := govv1.NewVote(id, owner, govv1.NewNonSplitVoteOption(option), "")
				must(g.Votes.Set(branch, collections.Join(id, owner), v))
			}
		}
		before := snapshot(branch, keys)
		must(gov.EndBlocker(branch, g))
		result.Cases = append(result.Cases, rotation{Name: tc.name, Pending: changes(result.Parent, before), Final: changes(before, snapshot(branch, keys))})
	}
	must(json.NewEncoder(os.Stdout).Encode(result))
}

// Use the real bank, distribution, account and v1 message keepers. Keep
// the cancellation response as well as the store delta for every case.
func governanceCancellation(ctx sdk.Context, keys map[string]*store.KVStoreKey, cdc codec.Codec,
	ak authkeeper.AccountKeeper, bk bankkeeper.BaseKeeper, k *keeper.Keeper, dk distkeeper.Keeper) {
	const id uint64 = 37
	owner := sdk.AccAddress(bytes.Repeat([]byte{1}, 20))
	voter := sdk.AccAddress(bytes.Repeat([]byte{2}, 20))
	recipient := sdk.AccAddress(bytes.Repeat([]byte{3}, 20))
	authority := ak.GetModuleAccount(ctx, "gov").GetAddress().String()
	g := govkeeper.NewKeeper(cdc, runtime.NewKVStoreService(keys["gov"]), &ak, &bk, k, &dk, nil, govtypes.DefaultConfig(), authority)
	server := govkeeper.NewMsgServerImpl(g)
	type outcome struct {
		Name           string
		Request        string
		Code           uint32
		Response       string
		Pending, Final records
	}
	result := struct {
		Parent records
		Cases  []outcome
	}{Parent: snapshot(ctx, keys)}
	for _, name := range []string{"deposits", "burn", "community", "new-account", "existing-account", "full", "round-to-zero", "wrong-proposer", "missing-proposer", "closed", "late", "absent"} {
		branch, _ := ctx.CacheContext()
		start := ctx.BlockTime().Add(-time.Hour)
		end := ctx.BlockTime()
		params := govv1.DefaultParams()
		params.ProposalCancelRatio = "0.5"
		params.ProposalCancelDest = ""
		signer := owner
		p := govv1.Proposal{Id: id, Status: govv1.StatusVotingPeriod, Proposer: owner.String(), VotingStartTime: &start, VotingEndTime: &end, DepositEndTime: &start}
		switch name {
		case "community":
			params.ProposalCancelDest = ak.GetModuleAddress(dist.ModuleName).String()
		case "new-account":
			params.ProposalCancelDest = recipient.String()
		case "existing-account":
			params.ProposalCancelDest = voter.String()
		case "full":
			params.ProposalCancelRatio = "1"
		case "round-to-zero":
			params.ProposalCancelRatio = "0.01"
			params.ProposalCancelDest = recipient.String()
		case "wrong-proposer":
			signer = voter
		case "missing-proposer":
			p.Proposer = ""
		case "closed":
			p.Status = govv1.StatusRejected
		case "late":
			end = ctx.BlockTime().Add(-time.Nanosecond)
		case "deposits":
			p.Status, p.VotingStartTime, p.VotingEndTime = govv1.StatusDepositPeriod, nil, nil
		}
		must(g.Params.Set(branch, params))
		if name != "absent" {
			for i, who := range []sdk.AccAddress{owner, voter} {
				coins := sdk.NewCoins(sdk.NewInt64Coin("uosmo", 11+2*int64(i)))
				must(bk.SendCoinsFromAccountToModule(branch, who, "gov", coins))
				must(g.Deposits.Set(branch, collections.Join(id, who), govv1.NewDeposit(id, who, coins)))
				p.TotalDeposit = sdk.Coins(p.TotalDeposit).Add(coins...)
			}
			must(g.SetProposal(branch, p))
			if name == "deposits" {
				must(g.InactiveProposalsQueue.Set(branch, collections.Join(start, id), id))
			} else if name != "closed" {
				must(g.ActiveProposalsQueue.Set(branch, collections.Join(end, id), id))
				vote := govv1.NewVote(id, voter, govv1.NewNonSplitVoteOption(govv1.OptionYes), "")
				must(g.Votes.Set(branch, collections.Join(id, voter), vote))
			}
		}
		msg := &govv1.MsgCancelProposal{ProposalId: id, Proposer: signer.String()}
		raw, err := msg.Marshal()
		must(err)
		before := snapshot(branch, keys)
		row := outcome{Name: name, Request: hex.EncodeToString(raw), Pending: changes(result.Parent, before)}
		cache, commit := branch.CacheContext()
		response, err := server.CancelProposal(cache, msg)
		if err != nil {
			_, row.Code, _ = sdkerrors.ABCIInfo(err, false)
		} else {
			raw, err = response.Marshal()
			must(err)
			row.Response = hex.EncodeToString(raw)
			commit()
		}
		row.Final = changes(before, snapshot(branch, keys))
		result.Cases = append(result.Cases, row)
	}
	must(json.NewEncoder(os.Stdout).Encode(result))
}
