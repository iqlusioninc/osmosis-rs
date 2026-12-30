// Run from an Osmosis v33.0.0 checkout with exit-79260043.json as the argument.
// Compute the payouts and read the trades recorded by the real ProtoRev hook.
package main

import (
	"encoding/json"
	"fmt"
	"os"

	storetypes "cosmossdk.io/store/types"
	codectypes "github.com/cosmos/cosmos-sdk/codec/types"
	"github.com/cosmos/cosmos-sdk/testutil"
	sdk "github.com/cosmos/cosmos-sdk/types"
	params "github.com/cosmos/cosmos-sdk/x/params/types"
	"github.com/osmosis-labs/osmosis/osmomath"
	"github.com/osmosis-labs/osmosis/v33/x/gamm/pool-models/balancer"
	gamm "github.com/osmosis-labs/osmosis/v33/x/gamm/types"
	"github.com/osmosis-labs/osmosis/v33/x/protorev/keeper"
)

type pools struct{ pool *balancer.Pool }

func (p pools) GetPoolAndPoke(_ sdk.Context, id uint64) (gamm.CFMMPoolI, error) {
	if p.pool.Id != id {
		return nil, fmt.Errorf("unknown pool %d", id)
	}
	return p.pool, nil
}

func must(err error) {
	if err != nil {
		panic(err)
	}
}

func main() {
	if len(os.Args) != 2 {
		fmt.Fprintln(os.Stderr, "usage: go run exit_hooks.go exit-79260043.json")
		os.Exit(2)
	}
	fixture, err := os.ReadFile(os.Args[1])
	must(err)
	var queries map[string]struct{ Response struct{ Value []byte } }
	must(json.Unmarshal(fixture, &queries))
	const key = "/abci_query?path=%22/store/gamm/key%22&data=0x0200000000000005be&height=79260043&prove=true"
	var envelope codectypes.Any
	must(envelope.Unmarshal(queries[key].Response.Value))
	for _, amount := range []string{"377819634325086715855", "3778196343250"} {
		var pool balancer.Pool
		must(pool.Unmarshal(envelope.Value))
		shares, ok := osmomath.NewIntFromString(amount)
		if !ok {
			panic("invalid shares")
		}
		key := storetypes.NewKVStoreKey("protorev")
		transient := storetypes.NewTransientStoreKey("transient_protorev")
		ctx := testutil.DefaultContext(key, transient)
		ps := params.NewSubspace(nil, nil, key, transient, "protorev")
		k := keeper.NewKeeper(nil, key, transient, ps, nil, nil, pools{&pool}, nil, nil, nil, nil)
		out, err := pool.ExitPool(ctx, shares, pool.GetExitFee(ctx))
		must(err)
		k.Hooks().AfterExitPool(ctx, nil, pool.Id, shares, out)
		swaps, err := k.GetSwapsToBackrun(ctx)
		must(err)
		fmt.Printf("%s\t%s\t%d", shares, out, len(swaps.Trades))
		for _, swap := range swaps.Trades {
			fmt.Printf("\t%d\t%s\t%s", swap.Pool, swap.TokenIn, swap.TokenOut)
		}
		fmt.Println()
	}
}
