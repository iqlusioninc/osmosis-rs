// Run from the Osmosis v33.0.0 module. Print the threshold and store key
// for each new downtime entry written by the v33 BeginBlock keeper.
package main

import (
	"bytes"
	"fmt"
	"time"

	storetypes "cosmossdk.io/store/types"
	"github.com/cosmos/cosmos-sdk/testutil"
	sdk "github.com/cosmos/cosmos-sdk/types"
	downtime "github.com/osmosis-labs/osmosis/v33/x/downtime-detector"
	"github.com/osmosis-labs/osmosis/v33/x/downtime-detector/types"
)

func writes(gap time.Duration) map[string]bool {
	key := storetypes.NewKVStoreKey(types.StoreKey)
	ctx := testutil.DefaultContext(key, storetypes.NewTransientStoreKey("transient"))
	keeper := downtime.NewKeeper(key)
	last := time.Date(2024, 2, 29, 23, 59, 40, 123456789, time.UTC)
	keeper.StoreLastBlockTime(ctx, last)
	current := last.Add(gap)
	keeper.BeginBlock(ctx.WithBlockTime(current))
	iter := ctx.KVStore(key).Iterator(nil, nil)
	defer iter.Close()
	keys := map[string]bool{}
	for ; iter.Valid(); iter.Next() {
		if !bytes.Equal(iter.Value(), sdk.FormatTimeBytes(current)) {
			panic("wrong timestamp")
		}
		keys[string(iter.Key())] = true
	}
	lastKey := string(types.GetLastBlockTimestampKey())
	if !keys[lastKey] {
		panic("missing last block")
	}
	delete(keys, lastKey)
	return keys
}

func main() {
	seen := map[string]bool{}
	types.DowntimeToDuration.Ascend(0, func(kind types.Downtime, gap time.Duration) bool {
		below, at := writes(gap-1), writes(gap)
		if len(below) != len(seen) || len(at) != len(seen)+1 {
			panic("wrong count")
		}
		for k := range seen {
			if !below[k] || !at[k] {
				panic("missing shorter interval")
			}
		}
		k := string(types.GetLastDowntimeOfLengthKey(kind))
		if !at[k] || below[k] {
			panic("threshold mismatch")
		}
		fmt.Printf("%d\t%s\n", int64(gap/time.Second), k)
		seen[k] = true
		return true
	})
}
