// Run with go run from the Osmosis v33.0.0 checkout. Capture the keeper
// delta after committing successful MsgBeginUnlocking calls only.
package main

import (
	"bytes"
	"encoding/hex"
	"encoding/json"
	"os"
	"time"

	errors "cosmossdk.io/errors"
	store "cosmossdk.io/store/types"
	"github.com/cosmos/cosmos-sdk/codec"
	"github.com/cosmos/cosmos-sdk/testutil"
	sdk "github.com/cosmos/cosmos-sdk/types"
	params "github.com/cosmos/cosmos-sdk/x/params/types"
	"github.com/osmosis-labs/osmosis/v33/x/lockup/keeper"
	lock "github.com/osmosis-labs/osmosis/v33/x/lockup/types"
)

type rows map[string]string
type result struct {
	Name     string
	Sender   string
	Request  string
	Amino    json.RawMessage
	Parent   rows
	Code     uint32
	Response string
	Writes   rows
}

func check(err error) {
	if err != nil {
		panic(err)
	}
}
func entries(s store.KVStore) rows {
	m := rows{}
	it := s.Iterator(nil, nil)
	defer it.Close()
	for ; it.Valid(); it.Next() {
		m[hex.EncodeToString(it.Key())] = hex.EncodeToString(it.Value())
	}
	return m
}
func coins(text string) sdk.Coins {
	if text == "" {
		return nil
	}
	c, err := sdk.ParseCoinsNormalized(text)
	check(err)
	return c
}

func run(name, requested string) result {
	key := store.NewKVStoreKey("lockup")
	ctx := testutil.DefaultContext(key, store.NewTransientStoreKey("transient")).WithBlockTime(time.Unix(1750000000, 987654321).UTC())
	k := keeper.NewKeeper(key, nil, nil, nil, params.NewSubspace(nil, nil, nil, nil, "lockup"))
	owner := sdk.AccAddress(bytes.Repeat([]byte{0x39}, 20))
	other := sdk.AccAddress(bytes.Repeat([]byte{0x62}, 20))
	held := coins("101uosmo")
	if name == "multi" {
		held = coins("55uatom,101uosmo")
	}
	var end time.Time
	if name == "started" {
		end = ctx.BlockTime().Add(time.Minute)
	}
	period := lock.NewPeriodLock(47, owner, other.String(), time.Hour+23456789, end, held)
	check(k.InitializeAllLocks(ctx, []lock.PeriodLock{period}))
	k.SetLastLockID(ctx, 53)
	if name == "synthetic" {
		check(k.CreateSyntheticLockup(ctx, period.ID, "synthetic/denom", time.Minute, false))
	}
	signer := owner
	if name == "owner" {
		signer = other
	}
	id := period.ID
	if name == "missing" {
		id++
	}
	msg := lock.NewMsgBeginUnlocking(signer, id, coins(requested))
	check(msg.ValidateBasic())
	amino := codec.NewLegacyAmino()
	lock.RegisterCodec(amino)
	r := result{Name: name, Sender: hex.EncodeToString(signer), Parent: entries(ctx.KVStore(key)), Amino: amino.MustMarshalJSON(msg)}
	data, err := msg.Marshal()
	check(err)
	r.Request = hex.EncodeToString(data)
	cache, commit := ctx.CacheContext()
	response, err := keeper.NewMsgServerImpl(k).BeginUnlocking(cache, msg)
	if err != nil {
		_, r.Code, _ = errors.ABCIInfo(err, false)
	} else {
		data, err = response.Marshal()
		check(err)
		r.Response = hex.EncodeToString(data)
		commit()
	}
	d := entries(ctx.KVStore(key))
	for key, before := range r.Parent {
		if value, ok := d[key]; !ok {
			d[key] = "-"
		} else if before == value {
			delete(d, key)
		}
	}
	r.Writes = d
	return r
}

func main() {
	sdk.GetConfig().SetBech32PrefixForAccount("osmo", "osmopub")
	cases := []result{run("all", ""), run("exact", "101uosmo"), run("split", "18uosmo"), run("multi", ""), run("owner", ""), run("missing", ""), run("denom", "1uatom"), run("excess", "102uosmo"), run("started", ""), run("synthetic", "")}
	enc := json.NewEncoder(os.Stdout)
	enc.SetIndent("", "  ")
	check(enc.Encode(cases))
}
