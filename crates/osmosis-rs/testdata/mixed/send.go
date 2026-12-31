package main

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"os"
	"path/filepath"
	"time"

	cmttypes "github.com/cometbft/cometbft/types"
	"github.com/cosmos/cosmos-sdk/client/tx"
	"github.com/cosmos/cosmos-sdk/crypto/keys/secp256k1"
	sdk "github.com/cosmos/cosmos-sdk/types"
	"github.com/cosmos/cosmos-sdk/types/tx/signing"
	authsigning "github.com/cosmos/cosmos-sdk/x/auth/signing"
	bank "github.com/cosmos/cosmos-sdk/x/bank/types"
	staking "github.com/cosmos/cosmos-sdk/x/staking/types"
	osmo "github.com/osmosis-labs/osmosis/v33/app"
	tokenfactory "github.com/osmosis-labs/osmosis/v33/x/tokenfactory/types"
)

func send(args []string) {
	flags := flag.NewFlagSet("send", flag.ExitOnError)
	dir := flags.String("dir", "", "absolute fixture directory")
	out := flags.String("out", "", "write raw transaction to this new file")
	from := flags.Int("from", -1, "fixture sender index")
	to := flags.Int("to", -1, "fixture recipient, new admin, or validator index")
	kind := flags.String("kind", "send", "send, create, mint, burn, metadata, admin, delegate, swap, or reverse")
	amount := flags.Int64("amount", 0, "positive amount in base units for send, mint, burn, delegate, or swap")
	sequence := flags.Uint64("sequence", 0, "sender sequence")
	check(flags.Parse(args))
	requireDir(*dir)
	if !filepath.IsAbs(*out) {
		fail("expected an absolute transaction output path")
	}
	if *from < 0 || *from >= nodeCount {
		fail("expected -from index between 0 and %d", nodeCount-1)
	}
	switch *kind {
	case "send", "admin", "delegate":
		if *to < 0 || *to >= nodeCount {
			fail("expected -to index between 0 and %d", nodeCount-1)
		}
		if *kind != "delegate" && *from == *to {
			fail("expected distinct -from and -to accounts")
		}
	}
	switch *kind {
	case "send", "mint", "burn", "delegate", "swap", "reverse":
		if *amount <= 0 {
			fail("amount must be positive")
		}
	}
	var info fixture
	check(json.Unmarshal(must(os.ReadFile(filepath.Join(*dir, "nodes.json"))), &info))
	if info.ChainID != chainID || info.InitialHeight != initialHeight {
		fail("invalid fixture network")
	}
	var keys [nodeCount]string
	check(json.Unmarshal(must(os.ReadFile(filepath.Join(*dir, "keys.json"))), &keys))
	keyBytes := must(hex.DecodeString(keys[*from]))
	if len(keyBytes) != secp256k1.PrivKeySize {
		fail("invalid fixture user key")
	}
	key := &secp256k1.PrivKey{Key: keyBytes}
	sender := info.Nodes[*from]
	if sender.Address != sdk.AccAddress(key.PubKey().Address()).String() {
		fail("fixture user key does not match sender")
	}
	msg, gas, fee := fixtureMessage(*kind, *dir, info, sender, *to, *amount)

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	txConfig := osmo.GetEncodingConfig().TxConfig
	builder := txConfig.NewTxBuilder()
	builder.SetGasLimit(gas)
	builder.SetFeeAmount(sdk.NewCoins(sdk.NewInt64Coin(denom, fee)))
	check(builder.SetMsgs(msg))
	const mode = signing.SignMode_SIGN_MODE_DIRECT
	check(builder.SetSignatures(signing.SignatureV2{
		PubKey: key.PubKey(), Sequence: *sequence,
		Data: &signing.SingleSignatureData{SignMode: mode},
	}))
	signer := authsigning.SignerData{
		ChainID: chainID, AccountNumber: sender.AccountNumber, Sequence: *sequence,
		Address: sender.Address, PubKey: key.PubKey(),
	}
	signature := must(tx.SignWithPrivKey(ctx, mode, signer, builder, key, txConfig, *sequence))
	check(builder.SetSignatures(signature))
	raw := must(txConfig.TxEncoder()(builder.GetTx()))
	file := must(os.OpenFile(*out, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0o600))
	_, err := file.Write(raw)
	check(errors.Join(err, file.Close()))
	fmt.Printf("%X\n", sha256.Sum256(raw))
}

func fixtureMessage(kind, dir string, info fixture, sender nodeInfo, to int, amount int64) (sdk.Msg, uint64, int64) {
	const (
		subdenom   = "mixed"
		messageGas = 500_000
		messageFee = 100_000
	)
	if kind == "send" {
		from := must(sdk.AccAddressFromBech32(sender.Address))
		recipient := must(sdk.AccAddressFromBech32(info.Nodes[to].Address))
		msg := bank.NewMsgSend(from, recipient, sdk.NewCoins(sdk.NewInt64Coin(denom, amount)))
		return msg, 200_000, 10_000
	}
	if kind == "delegate" {
		genesis := must(cmttypes.GenesisDocFromFile(filepath.Join(dir, "genesis.json")))
		if genesis.ChainID != chainID || len(genesis.Validators) != nodeCount {
			fail("invalid fixture validator set")
		}
		// Genesis staking derives operator addresses from the same consensus addresses.
		operator := sdk.ValAddress(genesis.Validators[to].Address)
		return staking.NewMsgDelegate(sender.Address, operator.String(), sdk.NewInt64Coin(denom, amount)), messageGas, messageFee
	}

	if kind == "swap" || kind == "reverse" {
		msg := fixtureSwap(sender.Address, info.Pools, amount, kind == "reverse")
		return msg, 2_000_000, 150_000
	}

	token := must(tokenfactory.GetTokenDenom(sender.Address, subdenom))
	switch kind {
	case "create":
		gas := uint64(tokenfactory.DefaultCreationGasFee) + messageGas
		return tokenfactory.NewMsgCreateDenom(sender.Address, subdenom), gas, messageFee
	case "mint":
		return tokenfactory.NewMsgMint(sender.Address, sdk.NewInt64Coin(token, amount)), messageGas, messageFee
	case "burn":
		return tokenfactory.NewMsgBurn(sender.Address, sdk.NewInt64Coin(token, amount)), messageGas, messageFee
	case "metadata":
		metadata := bank.Metadata{
			Base: token, Display: subdenom, Name: "Mixed", Symbol: "MIXED",
			DenomUnits: []*bank.DenomUnit{{Denom: token}, {Denom: subdenom, Exponent: 6}},
		}
		return tokenfactory.NewMsgSetDenomMetadata(sender.Address, metadata), messageGas, messageFee
	case "admin":
		return tokenfactory.NewMsgChangeAdmin(sender.Address, token, info.Nodes[to].Address), messageGas, messageFee
	default:
		fail("unknown transaction kind %q", kind)
		return nil, 0, 0
	}
}
