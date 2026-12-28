// Encode the recorded poolmanager estimates with the Osmosis v33 Go types.
// Run in the v33.0.0 module with go-routes-79256000.json on standard input.
package main

import (
	"encoding/json"
	"os"

	"cosmossdk.io/math"
	"github.com/cosmos/cosmos-sdk/codec"
	codectypes "github.com/cosmos/cosmos-sdk/codec/types"
	"github.com/cosmos/gogoproto/proto"
	"github.com/osmosis-labs/osmosis/v33/x/poolmanager/client/queryproto"
	pm "github.com/osmosis-labs/osmosis/v33/x/poolmanager/types"
)

type estimate struct {
	Pools    []uint64
	Tokens   []string
	Amount   string
	ExactIn  bool `json:"exact_in"`
	Expected string
}

type wire struct {
	Method   string `json:"method"`
	Request  []byte `json:"request"`
	Response string `json:"response"`
}

func main() {
	var cases []estimate
	if err := json.NewDecoder(os.Stdin).Decode(&cases); err != nil {
		panic(err)
	}
	cdc := codec.NewProtoCodec(codectypes.NewInterfaceRegistry())
	var vectors []wire
	for _, c := range cases {
		if len(c.Pools) == 0 || len(c.Tokens) != len(c.Pools)+1 {
			panic("invalid route")
		}
		value, ok := math.NewIntFromString(c.Expected)
		if !ok {
			panic("missing estimate")
		}
		var request, response proto.Message
		method := "EstimateSwapExactAmountIn"
		if c.ExactIn {
			in := &queryproto.EstimateSwapExactAmountInRequest{PoolId: c.Pools[0], TokenIn: c.Amount + c.Tokens[0]}
			for i, id := range c.Pools {
				in.Routes = append(in.Routes, pm.SwapAmountInRoute{PoolId: id, TokenOutDenom: c.Tokens[i+1]})
			}
			request, response = in, &queryproto.EstimateSwapExactAmountInResponse{TokenOutAmount: value}
		} else {
			method = "EstimateSwapExactAmountOut"
			out := &queryproto.EstimateSwapExactAmountOutRequest{PoolId: c.Pools[0], TokenOut: c.Amount + c.Tokens[len(c.Pools)]}
			for i, id := range c.Pools {
				out.Routes = append(out.Routes, pm.SwapAmountOutRoute{PoolId: id, TokenInDenom: c.Tokens[i]})
			}
			request, response = out, &queryproto.EstimateSwapExactAmountOutResponse{TokenInAmount: value}
		}
		vectors = append(vectors, wire{method, cdc.MustMarshal(request), string(cdc.MustMarshalJSON(response))})
	}
	enc := json.NewEncoder(os.Stdout)
	enc.SetIndent("", "  ")
	if err := enc.Encode(vectors); err != nil {
		panic(err)
	}
}
