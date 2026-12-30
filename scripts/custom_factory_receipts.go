// Record Osmosis v33 tokenfactory calls from the Wasm custom messenger.
// Run with go run -mod=readonly /path/to/scripts/custom_factory_receipts.go
// in the v33.0.0 checkout. All accounts and state are local to this process.
package main

import (
	"encoding/hex"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"slices"
	"strings"

	errorsmod "cosmossdk.io/errors"
	"cosmossdk.io/log"
	storetypes "cosmossdk.io/store/types"
	wasmkeeper "github.com/CosmWasm/wasmd/x/wasm/keeper"
	wasmtypes "github.com/CosmWasm/wasmd/x/wasm/types"
	wasmvmtypes "github.com/CosmWasm/wasmvm/v2/types"
	tmproto "github.com/cometbft/cometbft/proto/tendermint/types"
	"github.com/cosmos/cosmos-sdk/codec"
	addresscodec "github.com/cosmos/cosmos-sdk/codec/address"
	codectypes "github.com/cosmos/cosmos-sdk/codec/types"
	"github.com/cosmos/cosmos-sdk/runtime"
	"github.com/cosmos/cosmos-sdk/testutil"
	sdk "github.com/cosmos/cosmos-sdk/types"
	sdkerrors "github.com/cosmos/cosmos-sdk/types/errors"
	authkeeper "github.com/cosmos/cosmos-sdk/x/auth/keeper"
	authtypes "github.com/cosmos/cosmos-sdk/x/auth/types"
	bankkeeper "github.com/cosmos/cosmos-sdk/x/bank/keeper"
	banktypes "github.com/cosmos/cosmos-sdk/x/bank/types"
	distkeeper "github.com/cosmos/cosmos-sdk/x/distribution/keeper"
	disttypes "github.com/cosmos/cosmos-sdk/x/distribution/types"
	params "github.com/cosmos/cosmos-sdk/x/params/types"
	"github.com/osmosis-labs/osmosis/v33/app"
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
	distribution    distkeeper.Keeper
	tf              *tfkeeper.Keeper
	contract, other sdk.AccAddress
	msg             wasmkeeper.Messenger
	fb              *fallback
	created         string
	feeRaw          []byte
	feeValue        string
}

func setup(contractBytes int) *env {
	akKey, bankKey, tfKey := storetypes.NewKVStoreKey("auth"), storetypes.NewKVStoreKey("bank"), storetypes.NewKVStoreKey("tokenfactory")
	paramKey, transKey := storetypes.NewKVStoreKey("params"), storetypes.NewTransientStoreKey("transient")
	distributionKey := storetypes.NewKVStoreKey("distribution")
	ctx := testutil.DefaultContextWithKeys(map[string]*storetypes.KVStoreKey{"auth": akKey, "bank": bankKey, "tokenfactory": tfKey, "params": paramKey, "distribution": distributionKey}, map[string]*storetypes.TransientStoreKey{"transient": transKey}, nil)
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
	distribution := distkeeper.NewKeeper(cdc, runtime.NewKVStoreService(distributionKey), ak, &bank, nil, "fee_collector", "osmo1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqmcn030")
	if err := distribution.FeePool.Set(ctx, disttypes.InitialFeePool()); err != nil {
		panic(err)
	}
	tf := tfkeeper.NewKeeper(tfKey, space, perms, ak, &bank, distribution)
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
	return &env{ctx: ctx, bank: bank, distribution: distribution, tf: &tf, contract: contract, other: other, msg: msg, fb: fb, feeRaw: feeRaw, feeValue: feeValue}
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

func defaultMain() {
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

func main() {
	cfg := sdk.GetConfig()
	cfg.SetBech32PrefixForAccount("osmo", "osmopub")
	cfg.SetBech32PrefixForValidator("osmovaloper", "osmovaloperpub")
	cfg.SetBech32PrefixForConsensusNode("osmovalcons", "osmovalconspub")
	caps := flag.Bool("caps", false, "run the capped submessage cases")
	postHome := flag.String("post-home", "", "append post-handler receipts using this app home (requires --caps)")
	fees := flag.Bool("fees", false, "record multi-denomination creation fees")
	queries := flag.Bool("queries", false, "record token factory query results at the VM boundary")
	flag.Parse()
	if *queries {
		runQueries()
		return
	}
	if *fees {
		runFees()
		return
	}
	if *caps {
		if *postHome == "" {
			runCaps(nil)
		} else {
			a := app.SetupWithCustomHome(false, *postHome)
			defer a.Close()
			encoding := app.MakeEncodingConfig()
			post := capPost{
				homeCtx: a.NewContextLegacy(false, tmproto.Header{Height: 1, ChainID: "osmosis-1"}),
				handler: app.NewPostHandler(a.AppCodec(), a.ProtoRevKeeper, a.SmartAccountKeeper, a.AccountKeeper, encoding.TxConfig.SignModeHandler()),
				tx:      encoding.TxConfig.NewTxBuilder().GetTx(),
			}
			runCaps(&post)
		}
		return
	}
	defaultMain()
}

const parentPreludeGas uint64 = 1000

type capPost struct {
	homeCtx sdk.Context
	handler sdk.PostHandler
	tx      sdk.Tx
}

func (post *capPost) receipt(meter storetypes.GasMeter, dispatchOutcome string, dispatchErr error) (string, error) {
	if dispatchOutcome == "parent_oog_panic" {
		return "skipped_dispatch_panic", dispatchErr
	}
	// The initialized app supplies the post-handler's module stores. Reuse
	// the dispatcher meter exactly. This synthetic tx has no swaps or
	// authenticator extension, so post does not need the tokenfactory state.
	ctx, _ := post.homeCtx.CacheContext()
	ctx = ctx.WithGasMeter(meter)
	return post.run(ctx, dispatchErr)
}

func (post *capPost) run(ctx sdk.Context, dispatchErr error) (outcome string, finalErr error) {
	defer func() {
		if recovered := recover(); recovered != nil {
			if _, isOutOfGas := recovered.(storetypes.ErrorOutOfGas); isOutOfGas {
				outcome = "parent_oog_panic"
				finalErr = errorsmod.Wrap(sdkerrors.ErrOutOfGas, "post-handler gas meter exhausted")
				return
			}
			panic(recovered)
		}
	}()
	_, err := post.handler(ctx, post.tx, false, dispatchErr == nil)
	if err != nil {
		return "returned_error", errors.Join(dispatchErr, err)
	}
	return "ok", dispatchErr
}

func cappedCase(post *capPost, name string, parentLimit, cap uint64, recipient string) {
	f := setup(32)
	denom := f.create("coin")
	input := fmt.Sprintf(`{"mint_tokens":{"denom":%q,"amount":"9","mint_to_address":%q}}`, denom, recipient)
	ctx := f.ctx.WithGasMeter(storetypes.NewGasMeter(parentLimit)).WithEventManager(sdk.NewEventManager())
	ctx.GasMeter().ConsumeGas(parentPreludeGas, "parent pre-charge")
	runCtx, commit := ctx.CacheContext()
	parentBefore := ctx.GasMeter().GasConsumed()
	parentRemaining := ctx.GasMeter().Limit() - parentBefore
	capApplied := cap < parentRemaining

	submessage := wasmvmtypes.SubMsg{
		Msg:      wasmvmtypes.CosmosMsg{Custom: json.RawMessage(input)},
		GasLimit: &cap,
		ReplyOn:  wasmvmtypes.ReplyNever,
	}
	dispatcher := wasmkeeper.NewMessageDispatcher(f.msg, nil)
	var dispatchErr error
	outcome := "ok"
	func() {
		defer func() {
			if recovered := recover(); recovered != nil {
				if _, isOutOfGas := recovered.(storetypes.ErrorOutOfGas); isOutOfGas {
					outcome = "parent_oog_panic"
					dispatchErr = errorsmod.Wrap(sdkerrors.ErrOutOfGas, "parent gas meter exhausted")
					return
				}
				panic(recovered)
			}
		}()
		_, dispatchErr = dispatcher.DispatchSubmessages(runCtx, f.contract, "", []wasmvmtypes.SubMsg{submessage})
	}()
	if dispatchErr != nil && outcome != "parent_oog_panic" {
		outcome = "returned_error"
	}
	afterRaw := ctx.GasMeter().GasConsumed()
	afterCharged := ctx.GasMeter().GasConsumedToLimit()
	codespace, code, _ := errorsmod.ABCIInfo(dispatchErr, false)

	eventsJSON := compactJSON(runCtx.EventManager().Events())
	stateJSON := compactJSON(capState(f, runCtx, denom))
	inputJSON := compactJSON(input)
	fmt.Printf("%s\t%d\t%d\t%d\t%d\t%t\t%s\t%d\t%s\t%d\t%d\t%d\t%d\t%s\t%s\t%s",
		name, parentLimit, parentRemaining, parentBefore, cap, capApplied, outcome, code, codespace,
		afterRaw, afterCharged, afterRaw-parentBefore, afterCharged-parentBefore, eventsJSON, stateJSON, inputJSON)
	if post != nil {
		postOutcome, finalErr := post.receipt(ctx.GasMeter(), outcome, dispatchErr)
		finalSpace, finalCode, _ := errorsmod.ABCIInfo(finalErr, false)
		// BaseApp.runTx reports the raw meter as GasUsed and charges the block
		// with the clipped meter. The message cache commits only on success.
		gasUsed := ctx.GasMeter().GasConsumed()
		blockCharge := ctx.GasMeter().GasConsumedToLimit()
		if finalErr == nil {
			commit()
		}
		fmt.Printf("\t%s\t%d\t%s\t%d\t%d\t%d\t%s",
			postOutcome, finalCode, finalSpace, gasUsed, blockCharge, gasUsed-afterRaw,
			compactJSON(capState(f, ctx, denom)))
	}
	fmt.Println()
}

func capState(f *env, ctx sdk.Context, denom string) map[string]string {
	// State inspection must not touch the meter being measured.
	snapshot := ctx.WithGasMeter(storetypes.NewInfiniteGasMeter())
	return map[string]string{
		"denom":         denom,
		"supply":        f.bank.GetSupply(snapshot, denom).Amount.String(),
		"contract":      f.bank.GetBalance(snapshot, f.contract, denom).Amount.String(),
		"other":         f.bank.GetBalance(snapshot, f.other, denom).Amount.String(),
		"contract_addr": f.contract.String(),
		"other_addr":    f.other.String(),
	}
}

func runCaps(post *capPost) {
	fmt.Print("case\tparent_limit\tparent_remaining_before\tparent_before\trequested_cap\tcap_applied\toutcome\tabci_code\tcodespace\tparent_after_raw\tparent_after_charged\tparent_increment_raw\tparent_increment_charged\tevents_json\tstate_json\tinput_json")
	if post != nil {
		fmt.Print("\tpost_outcome\tfinal_abci_code\tfinal_codespace\tfinal_gas_used\tfinal_block_gas_charge\tpost_gas_increment_raw\tfinal_state_json")
	}
	fmt.Println()
	other := sdk.AccAddress(strings.Repeat("\x22", 20))
	distribution := authtypes.NewModuleAddress("distribution")
	const requiredMintGas uint64 = 61970

	cappedCase(post, "cap-zero", 100000, 0, other.String())
	cappedCase(post, "cap-one-below-required", 100000, requiredMintGas-1, other.String())
	cappedCase(post, "cap-exact-required", 100000, requiredMintGas, other.String())
	cappedCase(post, "cap-one-above-required", 100000, requiredMintGas+1, other.String())
	cappedCase(post, "cap-equals-parent-remaining-one-below", parentPreludeGas+requiredMintGas-1, requiredMintGas-1, other.String())
	cappedCase(post, "cap-equals-parent-remaining-exact", parentPreludeGas+requiredMintGas, requiredMintGas, other.String())
	cappedCase(post, "cap-exceeds-parent-remaining", parentPreludeGas+requiredMintGas-1, requiredMintGas, other.String())
	cappedCase(post, "hook-code12-caught-over-cap", 1000000, 22200, other.String())
	cappedCase(post, "hook-code12-later-read", 1000000, 42500, other.String())
	cappedCase(post, "hook-code12-parent-shared-meter", parentPreludeGas+22200, 22200, other.String())
	cappedCase(post, "hook-code12-parent-settlement-oog", parentPreludeGas+23000, 22200, other.String())
	cappedCase(post, "module-failure-ample-cap", 200000, 100000, distribution.String())
	cappedCase(post, "module-failure-cap-exact", 200000, 42413, distribution.String())
	cappedCase(post, "module-failure-cap-one-below", 200000, 42412, distribution.String())
	if post != nil {
		const postGas uint64 = 1111
		const hookGas uint64 = 23124
		cappedCase(post, "success-post-one-below", parentPreludeGas+requiredMintGas+postGas-1, requiredMintGas, other.String())
		cappedCase(post, "success-post-exact", parentPreludeGas+requiredMintGas+postGas, requiredMintGas, other.String())
		cappedCase(post, "hook-code12-post-one-below", parentPreludeGas+hookGas+postGas-1, 22200, other.String())
		cappedCase(post, "hook-code12-post-exact", parentPreludeGas+hookGas+postGas, 22200, other.String())
		// KV.Get charges the flat lookup, key bytes, and value bytes separately.
		cappedCase(post, "hook-code12-post-flat-one-below", parentPreludeGas+hookGas+999, 22200, other.String())
		cappedCase(post, "hook-code12-post-flat-exact", parentPreludeGas+hookGas+1000, 22200, other.String())
		cappedCase(post, "hook-code12-post-key-one-below", parentPreludeGas+hookGas+1098, 22200, other.String())
		cappedCase(post, "hook-code12-post-key-exact", parentPreludeGas+hookGas+1099, 22200, other.String())
	}
}

type feeCharge struct {
	Label string
	Units uint64
}

type feeMeter struct {
	storetypes.GasMeter
	Trace []feeCharge
}

func (m *feeMeter) ConsumeGas(units storetypes.Gas, description string) {
	m.Trace = append(m.Trace, feeCharge{description, units})
	m.GasMeter.ConsumeGas(units, description)
}

func feeCase(name string, limit uint64, short bool) []feeCharge {
	f := setup(32)
	const first = "aaa"
	const second = "longerfee"
	params := tftypes.DefaultParams()
	params.DenomCreationFee = sdk.NewCoins(sdk.NewInt64Coin(first, 4), sdk.NewInt64Coin(second, 7))
	f.tf.SetParams(f.ctx, params)
	var secondFunds int64 = 13
	if short {
		secondFunds = 6
	}
	funds := sdk.NewCoins(sdk.NewInt64Coin(first, 4), sdk.NewInt64Coin(second, secondFunds))
	if err := f.bank.MintCoins(f.ctx, "tokenfactory", funds); err != nil {
		panic(err)
	}
	if err := f.bank.SendCoinsFromModuleToAccount(f.ctx, "tokenfactory", f.contract, funds); err != nil {
		panic(err)
	}

	meter := &feeMeter{GasMeter: storetypes.NewGasMeter(limit)}
	f.ctx = f.ctx.WithGasMeter(meter).WithEventManager(sdk.NewEventManager())
	var dispatchErr error
	status := "ok"
	func() {
		defer func() {
			if recovered := recover(); recovered != nil {
				if _, isOutOfGas := recovered.(storetypes.ErrorOutOfGas); isOutOfGas {
					status = "panic"
					dispatchErr = sdkerrors.ErrOutOfGas
					return
				}
				panic(recovered)
			}
		}()
		dispatchErr = f.dispatch(`{"create_denom":{"subdenom":"paid"}}`)
		if dispatchErr != nil {
			status = "error"
		}
	}()

	before := meter.GasConsumed()
	f.ctx = f.ctx.WithGasMeter(storetypes.NewInfiniteGasMeter())
	module := authtypes.NewModuleAddress("distribution")
	pool, err := f.distribution.FeePool.Get(f.ctx)
	if err != nil {
		panic(err)
	}
	_, registered := f.bank.GetDenomMetaData(f.ctx, f.denom("paid"))
	state := map[string]string{
		"creator_first":  balance(f, f.contract, first),
		"creator_second": balance(f, f.contract, second),
		"pool_first":     balance(f, module, first),
		"pool_second":    balance(f, module, second),
		"registered":     fmt.Sprint(registered),
		"community":      pool.CommunityPool.String(),
	}
	stateJSON := compactJSON(state)
	_, code, _ := errorsmod.ABCIInfo(dispatchErr, false)
	fmt.Printf("%s\t%d\t%s\t%d\t%d\t%s\n", name, limit, status, code, before, stateJSON)
	return meter.Trace
}

func runFees() {
	fmt.Println("case\tlimit\toutcome\tcode\tgas\tstate_json")
	trace := feeCase("paid-two-denoms", 2_000_000, false)
	feeCase("insufficient-second-denom", 2_000_000, true)
	blocking, tracking := feeHookLimits(trace)
	feeCase("blocking-second-denom", blocking, false)
	feeCase("tracking-first-denom", tracking, false)
}

func feeHookLimits(trace []feeCharge) (uint64, uint64) {
	config := storetypes.KVGasConfig()
	keyCost := func(denom string) uint64 {
		size := len(tftypes.GetDenomPrefixStore(denom)) + len(tftypes.BeforeSendHookAddressPrefixKey)
		return uint64(size) * config.ReadCostPerByte
	}
	flat := feeCharge{storetypes.GasReadCostFlatDesc, config.ReadCostFlat}
	first := feeCharge{storetypes.GasReadPerByteDesc, keyCost("aaa")}
	second := feeCharge{storetypes.GasReadPerByteDesc, keyCost("longerfee")}
	empty := feeCharge{storetypes.GasReadPerByteDesc, 0}
	// Locate the four absent hook-key reads using their distinct key costs.
	pattern := []feeCharge{flat, first, empty, flat, second, empty, flat, first, empty, flat, second, empty}
	var prefix uint64
	for i, charge := range trace {
		if slices.Equal(trace[i:min(i+len(pattern), len(trace))], pattern) {
			// A paired short-denom tracking read would fit at the blocking
			// limit. The actual next blocking read has the longer key.
			return prefix + 2*flat.Units + 2*first.Units,
				prefix + 2*flat.Units + first.Units + second.Units
		}
		prefix += charge.Units
	}
	panic("configured fee trace did not contain the expected hook reads")
}

// Record exactly what RustQuery hands the contract, including the distinction
// between a contract error and a system error. Read the setup bytes before
// resetting the meter so the fixture contains only the query's gas.
func runQueries() {
	fmt.Println("case\tauthority_hex\tgas\trequest\tresult")
	creator := sdk.AccAddress(strings.Repeat("\x11", 32))
	denom := fullDenom(creator, "querycoin")
	full := func(addr, sub string) string {
		return `{"full_denom":{"creator_addr":` + compactJSON(addr) + `,"subdenom":` + compactJSON(sub) + `}}`
	}
	admin := `{"denom_admin":{"subdenom":"` + denom + `"}}`
	create := func(e *env) { e.create("querycoin") }
	cases := []struct {
		name, raw string
		pre       func(*env)
	}{
		{"full-denom", full(creator.String(), "querycoin"), nil},
		{"full-denom-short", full(sdk.AccAddress(creator[:20]).String(), "uasset/test"), nil},
		{"full-denom-uppercase", full(strings.ToUpper(creator.String()), "Coin"), nil},
		{"full-denom-invalid-address", full("invalid", "querycoin"), nil},
		{"full-denom-address-length", full(sdk.AccAddress(creator[:11]).String(), "querycoin"), nil},
		{"full-denom-invalid-subdenom", full(creator.String(), "a b"), nil},
		{"full-denom-long", full(creator.String(), strings.Repeat("a", 45)), nil},
		{"full-denom-type", `{"full_denom":{"creator_addr":true}}`, nil},
		{"admin-present", admin, create},
		{"admin-uppercase", admin, func(e *env) {
			d := e.create("querycoin")
			_, err := tfkeeper.NewMsgServerImpl(*e.tf).ChangeAdmin(e.ctx, tftypes.NewMsgChangeAdmin(e.contract.String(), d, strings.ToUpper(e.other.String())))
			if err != nil {
				panic(err)
			}
		}},
		{"admin-missing", `{"denom_admin":{"subdenom":"factory/osmo1missing/querycoin"}}`, nil},
		{"admin-wrong-key", `{"denom_admin":{"denom":"` + denom + `"}}`, create},
		{"empty", `{}`, nil},
		{"null", `null`, nil},
		{"scalar", `5`, nil},
		{"admin-null", `{"denom_admin":null}`, nil},
		{"standalone-admin", `{"admin":{"denom":"` + denom + `"}}`, create},
		{"full-denom-null", `{"full_denom":null}`, nil},
		{"duplicate-merge", `{"full_denom":{"creator_addr":"` + creator.String() + `"},"full_denom":{"subdenom":"querycoin"}}`, nil},
		{"duplicate-fold", `{"full_denom":{"creator_addr":"` + creator.String() + `"},"FULL_DENOM":{"subdenom":"querycoin"}}`, nil},
		{"duplicate-reset", `{"full_denom":{"creator_addr":"` + creator.String() + `","subdenom":"querycoin"},"full_denom":null}`, nil},
		{"duplicate-admin", `{"denom_admin":{"subdenom":"` + denom + `"},"DENOM_ADMIN":{}}`, create},
		{"full-denom-first", `{"denom_admin":{},"full_denom":{"creator_addr":"` + creator.String() + `","subdenom":"coin"}}`, create},
		{"admin-arbitrary-bytes", admin, func(e *env) {
			e.tf.GetDenomPrefixStore(e.ctx, denom).Set([]byte(tftypes.DenomAuthorityMetadataKey), []byte{0x0a, 4, 0xff, 0xfe, '<', '&'})
		}},
		{"admin-malformed", admin, func(e *env) {
			e.tf.GetDenomPrefixStore(e.ctx, denom).Set([]byte(tftypes.DenomAuthorityMetadataKey), []byte{0x0a, 1})
		}},
	}
	for _, c := range cases {
		e := setup(32)
		if c.pre != nil {
			c.pre(e)
		}
		state := e.tf.GetDenomPrefixStore(e.ctx, denom).Get([]byte(tftypes.DenomAuthorityMetadataKey))
		ctx := e.ctx.WithGasMeter(storetypes.NewInfiniteGasMeter()).WithEventManager(sdk.NewEventManager())
		plugin := wasmbinding.CustomQuerier(wasmbinding.NewQueryPlugin(e.tf))
		handler := wasmkeeper.NewQueryHandler(ctx, wasmkeeper.QueryPlugins{Custom: plugin}, e.contract, wasmtypes.NewDefaultWasmGasRegister())
		input := `{"custom":` + c.raw + "}"
		response := wasmvmtypes.RustQuery(handler, []byte(input), 1_000_000_000)
		fmt.Printf("%s\t%x\t%d\t%s\t%s\n", c.name, state, ctx.GasMeter().GasConsumed(), input, compactJSON(response))
	}
}
