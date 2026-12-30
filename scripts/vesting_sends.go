// From the Osmosis v33.0.0 checkout, go run /path/to/scripts/vesting_sends.go.
// Pass stake for delegations, factory, factory-fee or factory-fee-oog for creation,
// factory-authority for administration, factory-supply for mint/burn, or factory-force for forced transfers.
// Use an isolated local chain. These test accounts have no external funds.
package main

import (
	"bytes"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"os"
	"slices"
	"sort"
	"strings"
	"time"

	sdkerrors "cosmossdk.io/errors"
	math "cosmossdk.io/math"
	storetypes "cosmossdk.io/store/types"
	abci "github.com/cometbft/cometbft/abci/types"
	"github.com/cosmos/cosmos-sdk/client"
	"github.com/cosmos/cosmos-sdk/crypto/keys/ed25519"
	"github.com/cosmos/cosmos-sdk/crypto/keys/secp256k1"
	sdk "github.com/cosmos/cosmos-sdk/types"
	typeserrors "github.com/cosmos/cosmos-sdk/types/errors"
	"github.com/cosmos/cosmos-sdk/types/tx/signing"
	authsigning "github.com/cosmos/cosmos-sdk/x/auth/signing"
	auth "github.com/cosmos/cosmos-sdk/x/auth/types"
	vest "github.com/cosmos/cosmos-sdk/x/auth/vesting/types"
	"github.com/cosmos/cosmos-sdk/x/bank/testutil"
	bank "github.com/cosmos/cosmos-sdk/x/bank/types"
	stakingkeeper "github.com/cosmos/cosmos-sdk/x/staking/keeper"
	staking "github.com/cosmos/cosmos-sdk/x/staking/types"
	"github.com/osmosis-labs/osmosis/v33/app"
	factorykeeper "github.com/osmosis-labs/osmosis/v33/x/tokenfactory/keeper"
	factory "github.com/osmosis-labs/osmosis/v33/x/tokenfactory/types"
)

const chain = "vesting-local-1"
const fee = 10000
const at = 1750000005

func registration() bool {
	return len(os.Args) == 2 && (os.Args[1] == "factory" || os.Args[1] == "factory-fee" || factoryFeeOOG() || os.Args[1] == "factory-authority" || os.Args[1] == "factory-supply" || os.Args[1] == "factory-force")
}

func factoryFeeOOG() bool {
	return len(os.Args) == 2 && (os.Args[1] == "factory-fee-oog" || os.Args[1] == "factory-fee-oog-amino")
}

func factorySupply() bool { return len(os.Args) == 2 && os.Args[1] == "factory-supply" }
func factoryForce() bool  { return len(os.Args) == 2 && os.Args[1] == "factory-force" }

var moduleAccountCapture []sdk.AccAddress
var registeredModuleAddresses []string

type records map[string]string
type receipt struct {
	Name      string
	Tx        string
	Code      uint32
	Gas       uint64
	GasWanted uint64    `json:",omitempty"`
	Data      string    `json:",omitempty"`
	FeeProbe  *feeProbe `json:",omitempty"`
	Final     records
}

func must(err error) {
	if err != nil {
		panic(err)
	}
}

func native(n int64) sdk.Coins { return sdk.NewCoins(sdk.NewInt64Coin("uosmo", n)) }

func signed(ctx sdk.Context, cfg client.TxConfig, key *secp256k1.PrivKey, account sdk.AccountI, amount int64, mode signing.SignMode, msgs ...sdk.Msg) sdk.Tx {
	gasLimit := uint64(300000)
	if registration() {
		gasLimit = 1_200_000
	} else if len(msgs) > 2 {
		gasLimit = 600000
	}
	return signedWithGas(ctx, cfg, key, account, amount, mode, gasLimit, msgs...)
}

func signedWithGas(ctx sdk.Context, cfg client.TxConfig, key *secp256k1.PrivKey, account sdk.AccountI, amount int64, mode signing.SignMode, gasLimit uint64, msgs ...sdk.Msg) sdk.Tx {
	data := &signing.SingleSignatureData{SignMode: mode}
	sig := signing.SignatureV2{PubKey: key.PubKey(), Data: data, Sequence: account.GetSequence()}
	builder := cfg.NewTxBuilder()
	must(builder.SetMsgs(msgs...))
	builder.SetGasLimit(gasLimit)
	builder.SetFeeAmount(native(amount))
	must(builder.SetSignatures(sig))
	signer := authsigning.SignerData{Address: account.GetAddress().String(), ChainID: chain, AccountNumber: account.GetAccountNumber(), Sequence: sig.Sequence}
	raw, err := authsigning.GetSignBytesAdapter(ctx, cfg.SignModeHandler(), mode, signer, builder.GetTx())
	must(err)
	data.Signature, err = key.Sign(raw)
	must(err)
	must(builder.SetSignatures(sig))
	return builder.GetTx()
}

// Keep the bank and auth inputs for the deterministic test accounts,
// omitting unrelated validators generated during the Go app's setup.
func validator(a *app.OsmosisApp, ctx sdk.Context) sdk.ValAddress {
	pub := ed25519.GenPrivKeyFromSecret([]byte("osmosis-rs local staking validator")).PubKey()
	operator := sdk.ValAddress(pub.Address())
	owner := sdk.AccAddress(operator)
	a.AccountKeeper.SetAccount(ctx, a.AccountKeeper.NewAccountWithAddress(ctx, owner))
	stake := sdk.NewInt64Coin("uosmo", 2000000)
	must(testutil.FundAccount(ctx, a.BankKeeper, owner, sdk.NewCoins(stake)))
	rate := math.LegacyNewDecWithPrec(1, 1)
	commission := staking.NewCommissionRates(rate, rate, rate)
	msg, err := staking.NewMsgCreateValidator(operator.String(), pub, stake, staking.NewDescription("local", "", "", "", ""), commission, math.OneInt())
	must(err)
	_, err = stakingkeeper.NewMsgServerImpl(a.StakingKeeper).CreateValidator(ctx, msg)
	must(err)
	return operator
}

func capture(a *app.OsmosisApp, ctx sdk.Context, owners []sdk.AccAddress, operator sdk.ValAddress) records {
	out := records{}
	names := []string{"acc", "bank", "wasm", "params", "txfees"}
	if registration() {
		names = append(names, "tokenfactory", "distribution")
	}
	if len(operator) != 0 {
		names = append(names, "staking", "distribution")
	}
	for _, name := range names {
		it := ctx.KVStore(a.GetKey(name)).Iterator(nil, nil)
		for ; it.Valid(); it.Next() {
			k, v := it.Key(), it.Value()
			include := false
			switch name {
			case "acc":
				include = bytes.Equal(k, []byte{0}) || bytes.Equal(k, []byte{2})
				for _, addr := range owners {
					include = include || bytes.Equal(k, append([]byte{1}, addr...)) || bytes.Equal(v, addr)
				}
				if factoryForce() {
					for _, addr := range moduleAccountCapture {
						include = include || bytes.Equal(k, append([]byte{1}, addr...)) || bytes.Equal(v, addr)
					}
				}
			case "bank":
				include = len(k) > 0 && (k[0] == 5 || k[0] == 4)
				if registration() && (bytes.Equal(k, []byte("\x00uosmo")) || bytes.HasPrefix(k, []byte("\x00factory/")) || bytes.HasPrefix(k, []byte("\x01factory/"))) {
					include = true
				}
				for _, addr := range owners {
					include = include || bytes.Contains(k, addr)
				}
			case "staking", "distribution":
				include = len(k) == 1 || len(operator) != 0 && (bytes.Contains(k, operator) || bytes.Equal(v, operator))
			case "tokenfactory":
				include = bytes.HasPrefix(k, []byte("denoms|")) || bytes.HasPrefix(k, []byte("creator|"))
			case "wasm":
				include = bytes.Equal(k, []byte{8})
			case "params":
				include = string(k) == "smartaccount/IsSmartAccountActive" || registration() && strings.HasPrefix(string(k), "tokenfactory/")
			case "txfees":
				include = string(k) == "base_denom"
			}
			if include {
				out[fmt.Sprintf("%s/%x", name, k)] = hex.EncodeToString(v)
			}
		}
		must(it.Close())
	}
	return out
}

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

func main() {
	withStake := len(os.Args) == 2 && os.Args[1] == "stake"
	if withStake {
		// Build the local validator set with the Osmosis staking token.
		sdk.DefaultBondDenom = "uosmo"
	}
	home, err := os.MkdirTemp("", "osmosis-bank-")
	must(err)
	defer os.RemoveAll(home)
	a := app.SetupWithCustomHomeAndChainId(false, home, chain)
	defer a.Close()
	_, err = a.FinalizeBlock(&abci.RequestFinalizeBlock{Height: 1, Time: time.Unix(at, 123456789).UTC()})
	must(err)
	ctx := a.GetContextForFinalizeBlock(nil)
	if ctx.BlockTime().Unix() != at || ctx.ChainID() != chain {
		panic("wrong app context")
	}
	must(a.TxFeesKeeper.SetBaseDenom(ctx, "uosmo"))
	cfg := app.MakeEncodingConfig().TxConfig
	ak, bk := a.AccountKeeper, a.BankKeeper
	dest := sdk.AccAddress(bytes.Repeat([]byte{0x44}, 20))
	ak.SetAccount(ctx, ak.NewAccountWithAddress(ctx, dest))
	collector := ak.GetModuleAccount(ctx, auth.FeeCollectorName)
	owners := []sdk.AccAddress{dest, collector.GetAddress()}
	var operator sdk.ValAddress
	if withStake {
		operator = validator(a, ctx)
		owners = append(owners, ak.GetModuleAddress(staking.NotBondedPoolName))
	}
	names := []string{"continuous", "delayed", "periodic", "permanent"}
	if registration() {
		names = names[:2]
		owners = append(owners, ak.GetModuleAddress("distribution"))
		params := factory.DefaultParams()
		if os.Args[1] == "factory-fee" {
			params.DenomCreationFee = native(17)
		}
		if factoryFeeOOG() {
			names = []string{"fee-fresh-key", "fee-known-key"}
			params.DenomCreationFee = sdk.NewCoins(sdk.NewInt64Coin("uatom", 4), sdk.NewInt64Coin("uosmo", 7))
		}
		a.TokenFactoryKeeper.SetParams(ctx, params)
	}
	if factorySupply() {
		names = []string{"admin-a", "admin-b"}
		owners = append(owners, ak.GetModuleAddress(factory.ModuleName), collector.GetAddress())
	}
	if factoryForce() {
		names = []string{"force-a", "force-b"}
		addresses := make([]string, 0, len(app.ModuleAccountAddrs()))
		for address := range app.ModuleAccountAddrs() {
			addresses = append(addresses, address)
		}
		sort.Strings(addresses)
		registeredModuleAddresses = append(registeredModuleAddresses[:0], addresses...)
		moduleAccountCapture = moduleAccountCapture[:0]
		for _, address := range addresses {
			addr, err := sdk.AccAddressFromBech32(address)
			must(err)
			moduleAccountCapture = append(moduleAccountCapture, addr)
		}
	}
	var signers []*secp256k1.PrivKey
	var freshReceivers []sdk.AccAddress
	var zeroReceivers []sdk.AccAddress
	for i, name := range names {
		key := secp256k1.GenPrivKeyFromSecret([]byte("osmosis-rs local vesting " + name))
		signers = append(signers, key)
		owner := sdk.AccAddress(key.PubKey().Address())
		owners = append(owners, owner)
		if factorySupply() || factoryForce() {
			fresh := sdk.AccAddress(bytes.Repeat([]byte{byte(0x66 + i)}, 20))
			freshReceivers = append(freshReceivers, fresh)
			owners = append(owners, fresh)
			if factoryForce() {
				zero := sdk.AccAddress(bytes.Repeat([]byte{byte(0x76 + i)}, 20))
				zeroReceivers = append(zeroReceivers, zero)
				owners = append(owners, zero)
			}
		}
		base := auth.NewBaseAccount(owner, nil, ak.NextAccountNumber(ctx), 0)
		if i%2 != 0 {
			must(base.SetPubKey(key.PubKey()))
		}
		grant := &vest.BaseVestingAccount{
			BaseAccount: base, OriginalVesting: sdk.NewCoins(sdk.NewInt64Coin("uatom", 100), sdk.NewInt64Coin("uosmo", 9000)),
			DelegatedVesting: native(1000), DelegatedFree: native(100), EndTime: at + 5,
		}
		switch name {
		case "continuous":
			ak.SetAccount(ctx, &vest.ContinuousVestingAccount{BaseVestingAccount: grant, StartTime: at - 5})
		case "delayed":
			ak.SetAccount(ctx, &vest.DelayedVestingAccount{BaseVestingAccount: grant})
		case "periodic":
			periods := []vest.Period{
				{Length: 5, Amount: native(3000)},
				{Length: 5, Amount: sdk.NewCoins(sdk.NewInt64Coin("uatom", 100), sdk.NewInt64Coin("uosmo", 6000))},
			}
			ak.SetAccount(ctx, &vest.PeriodicVestingAccount{BaseVestingAccount: grant, StartTime: at - 5, VestingPeriods: periods})
		case "permanent":
			grant.EndTime = 0
			ak.SetAccount(ctx, &vest.PermanentLockedAccount{BaseVestingAccount: grant})
		default:
			if factorySupply() || factoryForce() || factoryFeeOOG() {
				ak.SetAccount(ctx, base)
			}
		}
		funds := int64(130000)
		if registration() {
			funds = 360000
		}
		if factorySupply() || factoryForce() {
			funds = 2_000_000
		}
		must(testutil.FundAccount(ctx, bk, owner, sdk.NewCoins(sdk.NewInt64Coin("uatom", 120), sdk.NewInt64Coin("uosmo", funds))))
	}
	if factoryForce() {
		if auction := ak.GetAccount(ctx, ak.GetModuleAddress("auction")); auction != nil {
			ak.RemoveAccount(ctx, auction)
		}
	}
	if factorySupply() || factoryForce() {
		server := factorykeeper.NewMsgServerImpl(*a.TokenFactoryKeeper)
		denoms := make([]string, len(signers))
		for i, key := range signers {
			owner := sdk.AccAddress(key.PubKey().Address())
			subdenom := "supply"
			initial := int64(10000)
			if factoryForce() {
				subdenom = "force"
				initial = 1000
			}
			denom, err := a.TokenFactoryKeeper.CreateDenom(ctx, owner.String(), subdenom)
			must(err)
			denoms[i] = denom
			_, err = server.Mint(ctx, factory.NewMsgMint(owner.String(), sdk.NewInt64Coin(denom, initial)))
			must(err)
		}
		if factorySupply() {
			for i, key := range signers {
				owner := sdk.AccAddress(key.PubKey().Address())
				other := sdk.AccAddress(signers[1-i].PubKey().Address())
				must(bk.SendCoins(ctx, owner, other, sdk.NewCoins(sdk.NewInt64Coin(denoms[i], 200))))
			}
		}
		if factoryForce() {
			for i := range signers {
				must(bk.SendCoins(ctx, sdk.AccAddress(signers[i].PubKey().Address()), dest, sdk.NewCoins(sdk.NewInt64Coin(denoms[i], 100))))
			}
		}
	}
	prev := capture(a, ctx, owners, operator)
	result := struct {
		Chain                     string
		Height, Time              int64
		Parent                    records
		RegisteredModuleAddresses []string `json:",omitempty"`
		Cases                     []receipt
	}{Chain: chain, Height: ctx.BlockHeight(), Time: ctx.BlockTime().Unix(), Parent: prev, RegisteredModuleAddresses: registeredModuleAddresses, Cases: nil}
	for i, key := range signers {
		owner := sdk.AccAddress(key.PubKey().Address())
		var other sdk.AccAddress
		var denom, otherDenom string
		if factorySupply() {
			other = sdk.AccAddress(signers[1-i].PubKey().Address())
			denom = "factory/" + owner.String() + "/supply"
			otherDenom = "factory/" + other.String() + "/supply"
		}
		if factoryForce() {
			other = sdk.AccAddress(signers[1-i].PubKey().Address())
			denom = "factory/" + owner.String() + "/force"
			otherDenom = "factory/" + other.String() + "/force"
		}
		spendable := func(d string) int64 { return bk.SpendableCoin(ctx, owner, d).Amount.Int64() }
		deliver := func(label string, mode signing.SignMode, charge int64, msgs ...sdk.Msg) {
			account := ak.GetAccount(ctx, owner)
			var tx sdk.Tx
			if factoryForce() && label == "scan-low-gas" {
				tx = signedWithGas(ctx, cfg, key, account, charge, mode, 90000, msgs...)
			} else {
				tx = signed(ctx, cfg, key, account, charge, mode, msgs...)
			}
			var probe *feeProbe
			if factoryFeeOOG() {
				create := msgs[0].(*factory.MsgCreateDenom)
				high, trace := probeCreationFee(a, cfg, tx, create)
				if high.KeeperCode != 0 {
					panic("high-gas creation fee probe failed")
				}
				block, track := creationHookLimits(trace)
				switch label {
				case "blocking-hook-post-oog":
					tx = signedWithGas(ctx, cfg, key, account, charge, mode, high.AnteGas+block, msgs...)
				case "tracking-hook-oog":
					tx = signedWithGas(ctx, cfg, key, account, charge, mode, high.AnteGas+track, msgs...)
				}
				actual, _ := probeCreationFee(a, cfg, tx, create)
				if actual.AnteGas != high.AnteGas {
					panic("replacement gas limit changed ante gas")
				}
				probe = &actual
			}
			encoded, err := cfg.TxEncoder()(tx)
			must(err)
			gas, txResult, deliverErr := a.SimDeliver(cfg.TxEncoder(), tx)
			after := capture(a, ctx, owners, operator)
			row := receipt{Name: names[i] + "/" + label, Tx: hex.EncodeToString(encoded), Gas: gas.GasUsed, FeeProbe: probe, Final: changes(prev, after)}
			if factorySupply() || factoryForce() || factoryFeeOOG() {
				row.GasWanted = gas.GasWanted
				if txResult != nil && len(txResult.Data) != 0 {
					row.Data = hex.EncodeToString(txResult.Data)
				}
			}
			if deliverErr != nil {
				_, row.Code, _ = sdkerrors.ABCIInfo(deliverErr, false)
				if registration() && (label == "new" || label == "nested") {
					panic(deliverErr)
				}
			}
			result.Cases = append(result.Cases, row)
			prev = after
		}
		direct := signing.SignMode_SIGN_MODE_DIRECT
		msg := func(to sdk.AccAddress, n int64) *bank.MsgSend { return bank.NewMsgSend(owner, to, native(n)) }
		if registration() {
			if factorySupply() {
				coin := func(d string, n int64) sdk.Coin { return sdk.NewInt64Coin(d, n) }
				mint := func(d string, n int64, to string) sdk.Msg {
					return factory.NewMsgMintTo(owner.String(), coin(d, n), to)
				}
				burn := func(d string, n int64, from string) sdk.Msg {
					return factory.NewMsgBurnFrom(owner.String(), coin(d, n), from)
				}
				direct := signing.SignMode_SIGN_MODE_DIRECT
				legacy := signing.SignMode_SIGN_MODE_LEGACY_AMINO_JSON
				deliver("mint-self", direct, 4*fee, mint(denom, 100, owner.String()))
				deliver("mint-other", direct, 4*fee, mint(denom, 75, other.String()))
				deliver("mint-fresh", direct, 4*fee, mint(denom, 33, freshReceivers[i].String()))
				deliver("mint-default", legacy, 4*fee, factory.NewMsgMint(owner.String(), coin(denom, 5)))
				deliver("mint-unauthorized", direct, 4*fee, mint(otherDenom, 11, owner.String()))
				deliver("mint-missing-denom", direct, 4*fee, mint("factory/"+owner.String()+"/missing", 1, owner.String()))
				deliver("mint-native-denom", direct, 4*fee, mint("uosmo", 1, owner.String()))
				deliver("mint-zero", direct, 4*fee, mint(denom, 0, owner.String()))
				deliver("mint-bad-recipient", direct, 4*fee, mint(denom, 1, "bad-address"))
				deliver("mint-module-recipient", direct, 4*fee, mint(denom, 1, ak.GetModuleAddress(factory.ModuleName).String()))
				deliver("burn-self", direct, 4*fee, burn(denom, 25, owner.String()))
				deliver("burn-other", legacy, 4*fee, burn(denom, 25, other.String()))
				deliver("burn-default", direct, 4*fee, factory.NewMsgBurn(owner.String(), coin(denom, 10)))
				deliver("burn-unauthorized", direct, 4*fee, burn(otherDenom, 1, owner.String()))
				deliver("burn-insufficient", direct, 4*fee, burn(denom, 1_000_000, owner.String()))
				deliver("burn-bad-source", direct, 4*fee, burn(denom, 1, "bad-address"))
				deliver("burn-zero", direct, 4*fee, burn(denom, 0, owner.String()))
				deliver("burn-module-source", direct, 4*fee, burn(denom, 1, ak.GetModuleAddress("fee_collector").String()))
				deliver("rollback", direct, 4*fee, mint(denom, 9, owner.String()), burn(denom, 1_000_000, owner.String()))
				ownerBalance := bk.GetBalance(ctx, owner, denom).Amount.Int64()
				otherBalance := bk.GetBalance(ctx, other, denom).Amount.Int64()
				freshBalance := bk.GetBalance(ctx, freshReceivers[i], denom).Amount.Int64()
				deliver("burn-zero-supply", direct, 4*fee, burn(denom, ownerBalance, owner.String()), burn(denom, otherBalance, other.String()), burn(denom, freshBalance, freshReceivers[i].String()))
				deliver("mint-reissue", direct, 4*fee, mint(denom, 1, owner.String()))
				continue
			}
			if factoryForce() {
				coin := func(d string, n int64) sdk.Coin { return sdk.NewInt64Coin(d, n) }
				force := func(d, from, to string, n int64) sdk.Msg {
					return factory.NewMsgForceTransfer(owner.String(), coin(d, n), from, to)
				}
				direct := signing.SignMode_SIGN_MODE_DIRECT
				legacy := signing.SignMode_SIGN_MODE_LEGACY_AMINO_JSON
				fresh := freshReceivers[i].String()
				zero := zeroReceivers[i].String()
				auction := ak.GetModuleAddress("auction").String()
				tokenfactory := ak.GetModuleAddress(factory.ModuleName).String()
				deliver("module-source-auction-before-allocation", direct, 4*fee, force(denom, auction, owner.String(), 1))
				deliver("self", direct, 4*fee, force(denom, owner.String(), owner.String(), 7))
				deliver("third-party", direct, 4*fee, force(denom, dest.String(), owner.String(), 13))
				deliver("zero-fresh", legacy, 4*fee, force(denom, owner.String(), zero, 0))
				deliver("fresh", direct, 4*fee, force(denom, owner.String(), fresh, 17))
				deliver("insufficient", direct, 4*fee, force(denom, owner.String(), dest.String(), 1_000_000))
				deliver("unauthorized", direct, 4*fee, force(otherDenom, owner.String(), dest.String(), 1))
				deliver("bad-source", direct, 4*fee, force(denom, "bad-address", dest.String(), 1))
				deliver("bad-destination", direct, 4*fee, force(denom, owner.String(), "bad-address", 1))
				deliver("module-destination-tokenfactory", direct, 4*fee, force(denom, owner.String(), tokenfactory, 1))
				deliver("invalid-amount", direct, 4*fee, factory.NewMsgForceTransfer(owner.String(), sdk.Coin{Denom: "bad denom", Amount: math.NewInt(1)}, owner.String(), dest.String()))
				deliver("negative-amount", direct, 4*fee, factory.NewMsgForceTransfer(owner.String(), sdk.Coin{Denom: denom, Amount: math.NewInt(-1)}, owner.String(), dest.String()))
				deliver("rollback", direct, 4*fee, force(denom, owner.String(), dest.String(), 7), force(denom, owner.String(), dest.String(), 1_000_000))
				deliver("amino", legacy, 4*fee, force(denom, owner.String(), dest.String(), 19))
				deliver("scan-low-gas", direct, 4*fee, force(denom, owner.String(), dest.String(), 1))
				continue
			}
			create := func(sub string) sdk.Msg { return factory.NewMsgCreateDenom(owner.String(), sub) }
			if factoryFeeOOG() {
				mode := direct
				if os.Args[1] == "factory-fee-oog-amino" && i == 1 {
					mode = signing.SignMode_SIGN_MODE_LEGACY_AMINO_JSON
				}
				// The fresh signer recovers before its first successful
				// message so the probe also covers first-key ante gas.
				deliver("blocking-hook-post-oog", mode, 4*fee, create("blocked"))
				deliver("tracking-hook-oog", mode, 4*fee, create("tracked"))
				deliver("paid", mode, 4*fee, create("paid"))
				if mode == signing.SignMode_SIGN_MODE_LEGACY_AMINO_JSON {
					deliver("empty", mode, 4*fee, create(""))
				}
				continue
			}
			if os.Args[1] == "factory-authority" {
				other := sdk.AccAddress(signers[1-i].PubKey().Address()).String()
				denom := func(creator string) string { return "factory/" + creator + "/vault/share" }
				mine := denom(owner.String())
				change := func(next string) sdk.Msg { return factory.NewMsgChangeAdmin(owner.String(), mine, next) }
				edit := func(base string, exp uint32) sdk.Msg {
					data := bank.Metadata{Base: base, Display: "share", Name: "Vault share", Symbol: "SHARE", Description: "Local share", URI: "https://example.org/metadata", URIHash: "opaque", DenomUnits: []*bank.DenomUnit{{Denom: base, Aliases: []string{"test"}}, {Denom: "share", Exponent: exp, Aliases: []string{"s", "SHARE"}}}}
					return factory.NewMsgSetDenomMetadata(owner.String(), data)
				}
				deliver("new", direct, 4*fee, create("vault/share"))
				deliver("other", direct, 4*fee, edit(denom(other), 6))
				deliver("same", direct, 4*fee, change(owner.String()))
				deliver("metadata", direct, 4*fee, edit(mine, 6))
				deliver("bad-metadata", direct, 4*fee, edit(mine, 0))
				deliver("rollback", direct, 4*fee, change(other), edit(mine, 9))
				deliver("handoff", direct, 4*fee, edit(mine, 9), change(other))
				deliver("old-admin", direct, 4*fee, change(owner.String()))
				deliver("old-metadata", direct, 4*fee, edit(mine, 6))
				continue
			}
			for _, row := range []struct{ name, sub string }{{"new", "share"}, {"duplicate", "share"}, {"native", "uosmo"}, {"nested", "vault/share"}} {
				deliver(row.name, direct, 4*fee, create(row.sub))
			}
			if os.Args[1] == "factory-fee" {
				// Message validation precedes transaction fees, even for a later entry.
				deliver("invalid", direct, 4*fee, create(strings.Repeat("x", 45)))
				deliver("invalid-batch", direct, 4*fee, create("pending"), create("bad space"))
				// Both failures must discard the first registration and pool credit.
				deliver("rolled-back", direct, 4*fee, create("retry"), create("retry"))
				deliver("gas", direct, 4*fee, create("retry"), create("over"))
				deliver("retry", direct, 4*fee, create("retry"))
				deliver("locked", direct, spendable("uosmo")-16, create("vest"))
			}
			continue
		}
		if len(operator) != 0 {
			delegate := func(n int64) sdk.Msg {
				return staking.NewMsgDelegate(owner.String(), operator.String(), sdk.NewInt64Coin("uosmo", n))
			}
			deliver("locked", direct, fee, delegate(2500))
			// Delegating locked coins reduces both the balance and the lock.
			// A self-send of all spendable coins must still succeed.
			deliver("batch", direct, 2*fee, delegate(500), msg(owner, spendable("uosmo")-2*fee), delegate(500))
			deliver("mixed", signing.SignMode_SIGN_MODE_LEGACY_AMINO_JSON, fee, delegate(7000))
			deliver("free", direct, fee, delegate(2000))
			deliver("rollback", direct, fee, delegate(500), msg(dest, 130000))
			deliver("short", direct, fee, delegate(130000))
			continue
		}
		deliver("first", direct, fee, msg(dest, 100))
		deliver("one-over", direct, fee, msg(dest, spendable("uosmo")-fee+1))
		deliver("self", direct, fee, msg(owner, spendable("uosmo")-fee+1))
		deliver("batch", direct, fee, msg(dest, 17), msg(dest, spendable("uosmo")-fee))
		for _, extra := range []int64{1, 0} {
			value := sdk.NewCoins(sdk.NewInt64Coin("uatom", spendable("uatom")+extra), sdk.NewInt64Coin("uosmo", 100))
			multi := &bank.MsgMultiSend{
				Inputs:  []bank.Input{{Address: owner.String(), Coins: value}},
				Outputs: []bank.Output{{Address: dest.String(), Coins: value}},
			}
			deliver(fmt.Sprintf("multi-%d", extra), direct, fee, multi)
		}
		deliver("exact", signing.SignMode_SIGN_MODE_LEGACY_AMINO_JSON, fee, msg(dest, spendable("uosmo")-fee))
		deliver("fee", direct, fee, msg(dest, 1))
	}
	enc := json.NewEncoder(os.Stdout)
	enc.SetIndent("", "  ")
	must(enc.Encode(result))
}

// feeProbe records the phases of the exact signed bytes without publishing
// either cache. The receipt itself comes from the app's real SimDeliver.
type feeProbe struct {
	AnteGas       uint64
	ThroughKeeper uint64
	KeeperCode    uint32
	Unwound       bool
}

type feeReadCharge struct {
	descriptor string
	units      uint64
}

type feeReadMeter struct {
	storetypes.GasMeter
	charges []feeReadCharge
}

func (m *feeReadMeter) ConsumeGas(units storetypes.Gas, descriptor string) {
	m.charges = append(m.charges, feeReadCharge{descriptor, units})
	m.GasMeter.ConsumeGas(units, descriptor)
}

func probeCreationFee(a *app.OsmosisApp, cfg client.TxConfig, tx sdk.Tx, create *factory.MsgCreateDenom) (feeProbe, []feeReadCharge) {
	bz, err := cfg.TxEncoder()(tx)
	must(err)
	decoded, err := cfg.TxDecoder()(bz)
	must(err)
	before, _ := a.GetContextForFinalizeBlock(bz).CacheContext()
	ante, err := a.AnteHandler()(before, decoded, false)
	must(err)
	trace := &feeReadMeter{GasMeter: ante.GasMeter()}
	probe := feeProbe{AnteGas: trace.GasConsumed()}
	msg, _ := ante.WithGasMeter(trace).CacheContext()
	func() {
		defer func() {
			if recovered := recover(); recovered != nil {
				if _, outOfGas := recovered.(storetypes.ErrorOutOfGas); !outOfGas {
					panic(recovered)
				}
				probe.Unwound = true
				err = typeserrors.ErrOutOfGas
			}
		}()
		_, err = factorykeeper.NewMsgServerImpl(*a.TokenFactoryKeeper).CreateDenom(msg, create)
	}()
	probe.ThroughKeeper = trace.GasConsumed()
	_, probe.KeeperCode, _ = sdkerrors.ABCIInfo(err, false)
	return probe, trace.charges
}

func creationHookLimits(trace []feeReadCharge) (uint64, uint64) {
	gas := storetypes.KVGasConfig()
	flat := feeReadCharge{storetypes.GasReadCostFlatDesc, gas.ReadCostFlat}
	keySize := len(factory.GetDenomPrefixStore("uatom")) + len(factory.BeforeSendHookAddressPrefixKey)
	key := feeReadCharge{storetypes.GasReadPerByteDesc, uint64(keySize) * gas.ReadCostPerByte}
	empty := feeReadCharge{storetypes.GasReadPerByteDesc, 0}
	pattern := []feeReadCharge{flat, key, empty, flat, key, empty, flat, key, empty, flat, key, empty}
	var prefix uint64
	for i, charge := range trace {
		if slices.Equal(trace[i:min(i+len(pattern), len(trace))], pattern) {
			// One byte charge crosses the blocking limit. At the
			// tracking limit both blocking reads exactly fit.
			tracking := prefix + 2*(flat.units+key.units)
			return tracking - 1, tracking
		}
		prefix += charge.units
	}
	panic("creation fee probe did not identify the four bank hook reads")
}
