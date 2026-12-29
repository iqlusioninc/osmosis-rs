// Compare full legacy Amino sign documents for inline contract messages.
// Run under the Osmosis v33.0.0 module with GOEXPERIMENT=nojsonv2.
package main

import (
	"context"
	"fmt"

	wasm "github.com/CosmWasm/wasmd/x/wasm/types"
	"github.com/cosmos/cosmos-sdk/codec"
	"github.com/cosmos/cosmos-sdk/codec/testutil"
	sdk "github.com/cosmos/cosmos-sdk/types"
	"github.com/cosmos/cosmos-sdk/types/tx/signing"
	authsigning "github.com/cosmos/cosmos-sdk/x/auth/signing"
	"github.com/cosmos/cosmos-sdk/x/auth/tx"
)

func main() {
	registry := testutil.CodecOptions{AccAddressPrefix: "osmo", ValAddressPrefix: "osmovaloper"}.NewInterfaceRegistry()
	wasm.RegisterInterfaces(registry)
	config := tx.NewTxConfig(codec.NewProtoCodec(registry), tx.DefaultSignModes)
	signer := authsigning.SignerData{
		Address: "osmo1mc36ksav9622w3taareeeqsqzp348rysk4e507",
		ChainID: "osmosis-1", AccountNumber: 123, Sequence: 4,
	}
	for i, payload := range []string{
		`{"z":9007199254740993,"a":[18446744073709551615,-9223372036854775809]}`,
		` {"b":[1000000000000000.25,-1344988459144.15625],"a":0.125} `,
		`{"n":[-0,-1.0,1e-6,1e-7,1e20,1e21,1.5e300,1e-400,5e-324]}`,
		`{"x":{"a":[],"b":true},"a":"<>&\u2028\u2029","\u0078":{"z":1,"c":null}}`,
		`{"special":"\ud800","n":777739888888888888888.77777}`,
		`{"bad":1e400,"bad":0}`,
	} {
		msg := &wasm.MsgExecuteContract{
			Sender: signer.Address, Contract: "osmo1sftalsx2jnnpn6az2zm989x68haenu49myd0g2",
			Msg: wasm.RawContractMessage(payload),
		}
		if i%2 == 1 {
			msg.Funds = sdk.NewCoins(sdk.NewInt64Coin("uosmo", 123))
		}
		wire, err := msg.Marshal()
		if err != nil {
			panic(err)
		}
		builder := config.NewTxBuilder()
		if err := builder.SetMsgs(msg); err != nil {
			panic(err)
		}
		builder.SetGasLimit(400000)
		doc, err := authsigning.GetSignBytesAdapter(context.Background(), config.SignModeHandler(), signing.SignMode_SIGN_MODE_LEGACY_AMINO_JSON, signer, builder.GetTx())
		if err != nil {
			if i != 5 {
				panic(err)
			}
			fmt.Printf("%x\t-\n", wire)
			continue
		}
		if i == 5 {
			panic("out-of-range number accepted")
		}
		fmt.Printf("%x\t%s\n", wire, doc)
	}
}
