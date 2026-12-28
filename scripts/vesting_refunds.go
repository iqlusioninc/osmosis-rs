// Run from the Osmosis v33.0.0 Go module. Compare the entire Any before
// and after a staking completion, including untouched grant and account fields.
package main

import (
	"bytes"
	"encoding/hex"
	"fmt"

	codectypes "github.com/cosmos/cosmos-sdk/codec/types"
	sdk "github.com/cosmos/cosmos-sdk/types"
	auth "github.com/cosmos/cosmos-sdk/x/auth/types"
	v "github.com/cosmos/cosmos-sdk/x/auth/vesting/types"
	"github.com/cosmos/gogoproto/proto"
)

type account interface {
	proto.Message
	TrackUndelegation(sdk.Coins)
}

func encode(a account) string {
	wrapper, err := codectypes.NewAnyWithValue(a)
	if err != nil {
		panic(err)
	}
	b, err := wrapper.Marshal()
	if err != nil {
		panic(err)
	}
	return hex.EncodeToString(b)
}

func main() {
	sdk.GetConfig().SetBech32PrefixForAccount("osmo", "osmopub")
	coin := sdk.NewInt64Coin
	owner := sdk.AccAddress(bytes.Repeat([]byte{0x35}, 20))
	for _, kind := range []string{"continuous", "delayed", "periodic", "permanent"} {
		for _, amount := range []int64{1, 3, 5, 10, 12} {
			original := sdk.NewCoins(coin("uatom", 21), coin("uosmo", 20))
			base := &v.BaseVestingAccount{
				BaseAccount:      &auth.BaseAccount{Address: owner.String(), AccountNumber: 88, Sequence: 9},
				OriginalVesting:  original,
				DelegatedVesting: sdk.NewCoins(coin("uatom", 19), coin("uosmo", 7)),
				DelegatedFree:    sdk.NewCoins(coin("uosmo", 3), coin("uzzz", 9)),
				EndTime:          100,
			}
			var entry account
			switch kind {
			case "continuous":
				entry = &v.ContinuousVestingAccount{BaseVestingAccount: base, StartTime: 50}
			case "delayed":
				entry = &v.DelayedVestingAccount{BaseVestingAccount: base}
			case "periodic":
				entry = &v.PeriodicVestingAccount{BaseVestingAccount: base, StartTime: 50,
					VestingPeriods: []v.Period{{Length: 20, Amount: sdk.NewCoins(coin("uatom", 21))}, {Length: 30, Amount: sdk.NewCoins(coin("uosmo", 20))}}}
			case "permanent":
				base.EndTime = 0
				entry = &v.PermanentLockedAccount{BaseVestingAccount: base}
			}
			before := encode(entry)
			entry.TrackUndelegation(sdk.NewCoins(coin("uosmo", amount)))
			fmt.Printf("%s\t%d\t%s\t%s\n", kind, amount, before, encode(entry))
		}
	}
}
