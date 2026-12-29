// Run from the Osmosis v33.0.0 Go module. Exercise the preference
// keeper and record the ordered calls it makes to staking.Delegate.
package main

import (
	"bytes"
	"context"
	"fmt"
	"strings"

	store "cosmossdk.io/store/types"
	sdk "github.com/cosmos/cosmos-sdk/types"
	staking "github.com/cosmos/cosmos-sdk/x/staking/types"
	"github.com/osmosis-labs/osmosis/osmomath"
	keeper "github.com/osmosis-labs/osmosis/v33/x/valset-pref"
	"github.com/osmosis-labs/osmosis/v33/x/valset-pref/types"
)

type stores struct {
	store.MultiStore
	data database
}
type database struct {
	store.KVStore
	entries map[string][]byte
}

func (s stores) GetKVStore(store.StoreKey) store.KVStore { return s.data }
func (s database) Get(key []byte) []byte                 { return s.entries[string(key)] }
func (s database) Set(key, value []byte)                 { s.entries[string(key)] = value }

type operators struct {
	types.StakingInterface
	statuses string
	calls    []string
}

func (o *operators) GetValidator(_ context.Context, addr sdk.ValAddress) (staking.Validator, error) {
	v := staking.Validator{OperatorAddress: addr.String(), Status: staking.Bonded}
	if o.statuses != "" {
		switch o.statuses[addr[0]-1] {
		case 'j':
			v.Jailed = true
		case 'u':
			v.Status = staking.Unbonding
		}
	}
	return v, nil
}

func (o *operators) Delegate(_ context.Context, _ sdk.AccAddress, tokens osmomath.Int, source staking.BondStatus, v staking.Validator, fromAccount bool) (osmomath.Dec, error) {
	if source != staking.Unbonded || !fromAccount {
		panic("wrong delegation source")
	}
	o.calls = append(o.calls, fmt.Sprintf("%s=%s", v.OperatorAddress, tokens))
	return osmomath.ZeroDec(), nil
}

func must(err error) {
	if err != nil {
		panic(err)
	}
}
func run(previous int, statuses string, amount int64, weights ...string) {
	ctx := sdk.Context{}.WithMultiStore(stores{data: database{entries: make(map[string][]byte)}}).WithGasMeter(store.NewInfiniteGasMeter())
	operators := new(operators)
	k := keeper.NewKeeper(store.NewKVStoreKey("valsetpref"), operators, nil, nil)
	delegator := sdk.AccAddress(bytes.Repeat([]byte{9}, 20)).String()
	validator := func(i int) string { return sdk.ValAddress(bytes.Repeat([]byte{byte(i + 1)}, 20)).String() }
	var before types.ValidatorSetPreferences
	for i := 0; i < previous; i++ {
		before.Preferences = append(before.Preferences, types.ValidatorPreference{ValOperAddress: validator(i + 4), Weight: osmomath.OneDec().QuoInt64(int64(previous))})
	}
	if previous > 0 {
		k.SetValidatorSetPreferences(ctx, delegator, before)
	}
	msg := types.MsgSetValidatorSetPreference{Delegator: delegator}
	for i, w := range weights {
		msg.Preferences = append(msg.Preferences, types.ValidatorPreference{ValOperAddress: validator(i), Weight: osmomath.MustNewDecFromStr(w)})
	}
	raw, err := msg.Marshal()
	must(err)
	must(msg.ValidateBasic())
	server := keeper.NewMsgServerImpl(&k)
	_, err = server.SetValidatorSetPreference(ctx, &msg)
	must(err)
	actual, ok := k.GetValidatorSetPreference(ctx, delegator)
	if !ok {
		panic("missing preferences")
	}
	operators.statuses = statuses
	_, err = server.DelegateToValidatorSet(ctx, &types.MsgDelegateToValidatorSet{Delegator: delegator, Coin: sdk.NewInt64Coin("uosmo", amount)})
	result := strings.Join(operators.calls, ",")
	if err != nil {
		if !strings.Contains(err.Error(), "bonded") {
			panic(err)
		}
		result = "none"
	}
	prior, err := before.Marshal()
	must(err)
	stored, err := actual.Marshal()
	must(err)
	fmt.Printf("%x\t%x\t%x\t%s\t%d\t%s\n", prior, raw, stored, statuses, amount, result)
}
func main() {
	conf := sdk.GetConfig()
	conf.SetBech32PrefixForAccount("osmo", "osmopub")
	conf.SetBech32PrefixForValidator("osmovaloper", "osmovaloperpub")
	run(0, "b", 17, "1")
	for _, n := range []int{0, 1, 3} {
		for _, states := range []string{"bbb", "jbb", "bub", "jju"} {
			run(n, states, 1007, "0.333", "0.333", "0.334")
		}
	}
	run(0, "bbb", 53, "0.0145", "0.0955", "0.89")
	run(0, "bb", 1003, "0.165", "0.835")
	run(0, "bbb", 1, "0.000000000000000001", "0.4", "0.599999999999999999")
	run(0, "bb", 997, "0.501", "0.502")
}
