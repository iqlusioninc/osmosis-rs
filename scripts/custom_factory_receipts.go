// Record Osmosis v33 tokenfactory calls from the Wasm custom messenger.
// Run with go run -mod=readonly /path/to/scripts/custom_factory_receipts.go
// in the v33.0.0 checkout. All accounts and state are local to this process.
package main

import (
	"encoding/hex"
	"encoding/json"
	"fmt"
	"strings"

	errorsmod "cosmossdk.io/errors"
	"cosmossdk.io/log"
	storetypes "cosmossdk.io/store/types"
	wasmkeeper "github.com/CosmWasm/wasmd/x/wasm/keeper"
	wasmvmtypes "github.com/CosmWasm/wasmvm/v2/types"
	"github.com/cosmos/cosmos-sdk/codec"
	addresscodec "github.com/cosmos/cosmos-sdk/codec/address"
	codectypes "github.com/cosmos/cosmos-sdk/codec/types"
	"github.com/cosmos/cosmos-sdk/runtime"
	"github.com/cosmos/cosmos-sdk/testutil"
	sdk "github.com/cosmos/cosmos-sdk/types"
	authkeeper "github.com/cosmos/cosmos-sdk/x/auth/keeper"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"
	bankkeeper "github.com/cosmos/cosmos-sdk/x/bank/keeper"
	banktypes "github.com/cosmos/cosmos-sdk/x/bank/types"
	params "github.com/cosmos/cosmos-sdk/x/params/types"
	"github.com/osmosis-labs/osmosis/v33/wasmbinding"
	tfkeeper "github.com/osmosis-labs/osmosis/v33/x/tokenfactory/keeper"
	tftypes "github.com/osmosis-labs/osmosis/v33/x/tokenfactory/types"
)

type fallback struct{ calls int }

func (f *fallback) DispatchMsg(_ sdk.Context, _ sdk.AccAddress, _ string, _ wasmvmtypes.CosmosMsg) ([]sdk.Event, [][]byte, [][]*codectypes.Any, error) {
	f.calls++
	return nil, nil, nil, nil
}

type env struct {
	ctx             sdk.Context
	bank            bankkeeper.BaseKeeper
	tf              *tfkeeper.Keeper
	contract, other sdk.AccAddress
	msg             wasmkeeper.Messenger
	fb              *fallback
	created         string
	feeRaw          []byte
	feeValue        string
}

func setup(contractBytes int) *env {
	cfg := sdk.GetConfig()
	cfg.SetBech32PrefixForAccount("osmo", "osmopub")
	cfg.SetBech32PrefixForValidator("osmovaloper", "osmovaloperpub")
	cfg.SetBech32PrefixForConsensusNode("osmovalcons", "osmovalconspub")
	akKey, bankKey, tfKey := storetypes.NewKVStoreKey("auth"), storetypes.NewKVStoreKey("bank"), storetypes.NewKVStoreKey("tokenfactory")
	paramKey, transKey := storetypes.NewKVStoreKey("params"), storetypes.NewTransientStoreKey("transient")
	ctx := testutil.DefaultContextWithKeys(map[string]*storetypes.KVStoreKey{"auth": akKey, "bank": bankKey, "tokenfactory": tfKey, "params": paramKey}, map[string]*storetypes.TransientStoreKey{"transient": transKey}, nil)
	registry := codectypes.NewInterfaceRegistry()
	authtypes.RegisterInterfaces(registry)
	cdc := codec.NewProtoCodec(registry)
	perms := map[string][]string{"tokenfactory": {authtypes.Minter, authtypes.Burner}, "distribution": nil, "protorev": nil}
	ak := authkeeper.NewAccountKeeper(cdc, runtime.NewKVStoreService(akKey), authtypes.ProtoBaseAccount, perms, addresscodec.NewBech32Codec("osmo"), "osmo", "osmo1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqmcn030")
	distributionAddr := authtypes.NewModuleAddress("distribution").String()
	protorevAddr := authtypes.NewModuleAddress("protorev").String()
	blocked := map[string]bool{distributionAddr: true, authtypes.NewModuleAddress("tokenfactory").String(): true, protorevAddr: false}
	bank := bankkeeper.NewBaseKeeper(cdc, runtime.NewKVStoreService(bankKey), ak, blocked, "osmo1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqmcn030", log.NewNopLogger())
	space := params.NewSubspace(cdc, codec.NewLegacyAmino(), paramKey, transKey, "tokenfactory")
	tf := tfkeeper.NewKeeper(tfKey, space, perms, ak, &bank, nil)
	bank.SetHooks(banktypes.NewMultiBankHooks(tf.Hooks()))
	tf.SetParams(ctx, tftypes.DefaultParams())
	feeRaw := space.GetRaw(ctx, tftypes.KeyDenomCreationFee)
	feeValue := fmt.Sprintf("%#v", tf.GetParams(ctx).DenomCreationFee)
	contract := sdk.AccAddress(strings.Repeat("\x11", contractBytes))
	other := sdk.AccAddress(strings.Repeat("\x22", 20))
	ak.SetAccount(ctx, ak.NewAccountWithAddress(ctx, contract))
	ak.SetAccount(ctx, ak.NewAccountWithAddress(ctx, other))
	for _, name := range []string{"tokenfactory", "distribution", "protorev"} {
		ma := authtypes.NewEmptyModuleAccount(name, perms[name]...)
		if err := ma.SetAccountNumber(ak.NextAccountNumber(ctx)); err != nil {
			panic(err)
		}
		ak.SetModuleAccount(ctx, ma)
	}
	fb := &fallback{}
	msg := wasmbinding.CustomMessageDecorator(&bank, &tf)(fb)
	return &env{ctx: ctx, bank: bank, tf: &tf, contract: contract, other: other, msg: msg, fb: fb, feeRaw: feeRaw, feeValue: feeValue}
}

func fullDenom(addr sdk.AccAddress, sub string) string {
	d, err := tftypes.GetTokenDenom(addr.String(), sub)
	if err != nil {
		panic(err)
	}
	return d
}

func (e *env) denom(sub string) string { return fullDenom(e.contract, sub) }

func (e *env) create(sub string) string {
	_, err := tfkeeper.NewMsgServerImpl(*e.tf).CreateDenom(e.ctx, tftypes.NewMsgCreateDenom(e.contract.String(), sub))
	if err != nil {
		panic(err)
	}
	e.created = e.denom(sub)
	return e.created
}

func (e *env) dispatch(raw string) error {
	cached, write := e.ctx.CacheContext()
	_, _, _, err := e.msg.DispatchMsg(cached, e.contract, "", wasmvmtypes.CosmosMsg{Custom: json.RawMessage(raw)})
	if err == nil {
		write()
	}
	return err
}

func (e *env) emit(name, raw string, err error) {
	space, code, _ := errorsmod.ABCIInfo(err, false)
	kind := "ok"
	if err != nil {
		kind = "error"
	}
	gas := e.ctx.GasMeter().GasConsumed()
	events := e.ctx.EventManager().Events()
	state := `{}`
	denom := e.created
	for _, event := range events {
		if event.Type == "create_denom" {
			for _, attr := range event.Attributes {
				if string(attr.Key) == tftypes.AttributeNewTokenDenom {
					denom = string(attr.Value)
				}
			}
		}
	}
	if denom == "" && strings.Contains(raw, "factory/") {
		start := strings.Index(raw, "factory/")
		tail := raw[start:]
		if end := strings.IndexAny(tail, `\"`); end >= 0 {
			denom = tail[:end]
		}
	}
	if denom != "" {
		meta, _ := e.bank.GetDenomMetaData(e.ctx, denom)
		admin := ""
		if a, err := e.tf.GetAuthorityMetadata(e.ctx, denom); err == nil {
			admin = a.Admin
		}
		module := authtypes.NewModuleAddress("distribution")
		protorev := authtypes.NewModuleAddress("protorev")
		snapshot := map[string]string{
			"denom":                             denom,
			"supply":                            e.bank.GetSupply(e.ctx, denom).Amount.String(),
			"contract":                          balance(e, e.contract, denom),
			"other":                             balance(e, e.other, denom),
			"distribution":                      balance(e, module, denom),
			"contract_addr":                     e.contract.String(),
			"other_addr":                        e.other.String(),
			"distribution_addr":                 module.String(),
			"distribution_blocked":              fmt.Sprint(e.bank.BlockedAddr(module)),
			"protorev_addr":                     protorev.String(),
			"protorev_blocked":                  fmt.Sprint(e.bank.BlockedAddr(protorev)),
			"metadata_base":                     meta.Base,
			"admin":                             admin,
			"params_denom_creation_fee_raw_hex": hex.EncodeToString(e.feeRaw),
			"params_denom_creation_fee_value":   e.feeValue,
		}
		state = compactJSON(snapshot)
	}
	input := compactJSON(raw)
	fmt.Printf("%s\t%s\t%d\t%s\t%d\t%s\t%s\t%s\t%d\t%s\n", name, kind, code, space, gas, compactJSON(events), state, input, e.fb.calls, strings.ReplaceAll(fmt.Sprint(err), "\t", " "))
}

func compactJSON(value any) string {
	b, err := json.Marshal(value)
	if err != nil {
		panic(err)
	}
	return string(b)
}

func balance(e *env, a sdk.AccAddress, d string) string {
	return e.bank.GetBalance(e.ctx, a, d).Amount.String()
}

func runN(name, raw string, n int, pre func(*env)) {
	e := setup(n)
	if pre != nil {
		pre(e)
	}
	e.ctx = e.ctx.WithGasMeter(storetypes.NewInfiniteGasMeter()).WithEventManager(sdk.NewEventManager())
	err := e.dispatch(raw)
	e.emit(name, raw, err)
}

func run(name, raw string, pre func(*env)) { runN(name, raw, 20, pre) }

func main() {
	fmt.Println("case\tresult\tabci_code\tcodespace\tgas\tevents_json\tstate_json\tinput_json\tfallback_calls\terror")
	run("create", `{"create_denom":{"subdenom":"json"}}`, nil)
	runN("create-contract-32-byte", `{"create_denom":{"subdenom":"wide"}}`, 32, nil)
	run("create-mint-precedence", `{"create_denom":{"subdenom":"precedence"},"mint_tokens":{"denom":"factory/x/y","amount":"3","mint_to_address":"`+sdk.AccAddress(strings.Repeat("\x22", 20)).String()+`"}}`, nil)
	run("mixed-number-decode-error", `{"create_denom":{"subdenom":"number"},"mint_tokens":{"denom":"x","amount":3}}`, nil)
	run("duplicate-create-merge", `{"create_denom":{"subdenom":"merged"},"CREATE_DENOM":{}}`, nil)
	// A later null resets the pointer; the wrapped messenger receives this message.
	run("duplicate-null-reset", `{"create_denom":{"subdenom":"ignored"},"CREATE_DENOM":null}`, nil)
	mint := func(to string) string {
		return `{"mint_tokens":{"denom":"` + fullDenom(sdk.AccAddress(strings.Repeat("\x11", 20)), "coin") + `","amount":"9","mint_to_address":"` + to + `"}}`
	}
	contract := sdk.AccAddress(strings.Repeat("\x11", 20))
	other := sdk.AccAddress(strings.Repeat("\x22", 20))
	module := authtypes.NewModuleAddress("distribution")
	protorev := authtypes.NewModuleAddress("protorev")
	wideContract := sdk.AccAddress(strings.Repeat("\x11", 32))
	run("mint-self", mint(contract.String()), func(e *env) { e.create("coin") })
	run("mint-other", mint(other.String()), func(e *env) { e.create("coin") })
	runN("mint-other-contract-32-byte", `{"mint_tokens":{"denom":"`+fullDenom(wideContract, "coin")+`","amount":"9","mint_to_address":"`+other.String()+`"}}`, 32, func(e *env) { e.create("coin") })
	run("mint-module", mint(module.String()), func(e *env) { e.create("coin") })
	run("mint-allowed-receiving-module-protorev", mint(protorev.String()), func(e *env) { e.create("coin") })
	run("mint-bad-address", mint("bad1address"), func(e *env) { e.create("coin") })
	run("mint-invalid-denom-and-bad-recipient", `{"mint_tokens":{"denom":"x","amount":"1","mint_to_address":"bad1address"}}`, nil)
	run("mint-zero-amount-preseeded-coin", `{"mint_tokens":{"denom":"`+fullDenom(contract, "coin")+`","amount":"0","mint_to_address":"`+contract.String()+`"}}`, func(e *env) { e.create("coin") })
	run("create-invalid-subdenom", `{"create_denom":{"subdenom":"bad!"}}`, nil)
	run("change-admin-invalid-denom", `{"change_admin":{"denom":"uosmo","new_admin_address":"`+other.String()+`"}}`, nil)
	run("duplicate-existing-denom-preseeded", `{"create_denom":{"subdenom":"duplicate"}}`, func(e *env) { e.create("duplicate") })
	run("change-admin-uppercase", `{"change_admin":{"denom":"`+fullDenom(contract, "coin")+`","new_admin_address":"`+strings.ToUpper(other.String())+`"}}`, func(e *env) { e.create("coin") })
	run("change-admin-empty", `{"change_admin":{"denom":"`+fullDenom(contract, "coin")+`","new_admin_address":""}}`, func(e *env) { e.create("coin") })
	run("burn-ignored-bad-from", `{"burn_tokens":{"denom":"`+fullDenom(contract, "coin")+`","amount":"4","burn_from_address":"not-bech32"}}`, func(e *env) {
		d := e.create("coin")
		_, err := tfkeeper.NewMsgServerImpl(*e.tf).Mint(e.ctx, tftypes.NewMsgMint(e.contract.String(), sdk.NewInt64Coin(d, 7)))
		if err != nil {
			panic(err)
		}
	})
	run("stale-admin-burn", `{"burn_tokens":{"denom":"`+fullDenom(contract, "coin")+`","amount":"1"}}`, func(e *env) {
		d := e.create("coin")
		_, err := tfkeeper.NewMsgServerImpl(*e.tf).ChangeAdmin(e.ctx, tftypes.NewMsgChangeAdmin(e.contract.String(), d, e.other.String()))
		if err != nil {
			panic(err)
		}
	})
}
