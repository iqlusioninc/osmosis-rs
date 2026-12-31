package main

import (
	"bytes"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"time"

	"cosmossdk.io/log"
	"cosmossdk.io/store/snapshots"
	snapshottypes "cosmossdk.io/store/snapshots/types"
	abci "github.com/cometbft/cometbft/abci/types"
	"github.com/cometbft/cometbft/config"
	"github.com/cometbft/cometbft/crypto/ed25519"
	"github.com/cometbft/cometbft/crypto/merkle"
	"github.com/cometbft/cometbft/p2p"
	"github.com/cometbft/cometbft/privval"
	cmtproto "github.com/cometbft/cometbft/proto/tendermint/types"
	sm "github.com/cometbft/cometbft/state"
	cmttypes "github.com/cometbft/cometbft/types"
	db "github.com/cosmos/cosmos-db"
	snapshotcli "github.com/cosmos/cosmos-sdk/client/snapshot"
	"github.com/cosmos/cosmos-sdk/crypto/keys/secp256k1"
	"github.com/cosmos/cosmos-sdk/testutil/sims"
	sdk "github.com/cosmos/cosmos-sdk/types"
	auth "github.com/cosmos/cosmos-sdk/x/auth/types"
	bank "github.com/cosmos/cosmos-sdk/x/bank/types"
	slashing "github.com/cosmos/cosmos-sdk/x/slashing/types"
	staking "github.com/cosmos/cosmos-sdk/x/staking/types"
	osmo "github.com/osmosis-labs/osmosis/v33/app"
	mint "github.com/osmosis-labs/osmosis/v33/x/mint/types"
	poolincentives "github.com/osmosis-labs/osmosis/v33/x/pool-incentives/types"
	txfees "github.com/osmosis-labs/osmosis/v33/x/txfees/types"
	epochs "github.com/osmosis-labs/osmosis/x/epochs/types"
)

func initFixture(dir string, withPools bool) {
	check(os.Mkdir(dir, 0o700))
	seed := filepath.Join(dir, "seed")
	check(os.MkdirAll(filepath.Join(seed, "data"), 0o700))
	chunkStore := must(snapshots.NewStore(db.NewMemDB(), filepath.Join(seed, "chunks")))
	app := openApp(seed, log.NewNopLogger(), chunkStore)

	info := fixture{ChainID: chainID, InitialHeight: initialHeight}
	seedTime := time.Now().UTC().Truncate(time.Millisecond)
	genesis := &cmttypes.GenesisDoc{
		ChainID:         chainID,
		InitialHeight:   initialHeight,
		GenesisTime:     seedTime.Add(time.Millisecond),
		ConsensusParams: cmttypes.DefaultConsensusParams(),
		AppState:        json.RawMessage("{}"),
	}
	genesis.ConsensusParams.Block.MaxBytes = 5 * 1024 * 1024
	genesis.ConsensusParams.Block.MaxGas = 6_000_000

	var keys [nodeCount]string
	var accounts []auth.GenesisAccount
	var balances []bank.Balance
	var validators []*cmttypes.Validator
	for i := range nodeCount {
		cfg := nodeConfig(filepath.Join(dir, strconv.Itoa(i)))
		check(os.MkdirAll(filepath.Dir(cfg.PrivValidatorKeyFile()), 0o700))
		check(os.MkdirAll(cfg.DBDir(), 0o700))
		validator := privval.NewFilePV(ed25519.GenPrivKey(), cfg.PrivValidatorKeyFile(), cfg.PrivValidatorStateFile())
		validator.Save()
		pubKey := must(validator.GetPubKey())
		genesis.Validators = append(genesis.Validators, cmttypes.GenesisValidator{PubKey: pubKey, Power: 1})
		validators = append(validators, cmttypes.NewValidator(pubKey, 1))
		nodeKey := must(p2p.LoadOrGenNodeKey(cfg.NodeKeyFile()))

		key := secp256k1.GenPrivKey()
		address := sdk.AccAddress(key.PubKey().Address())
		accounts = append(accounts, auth.NewBaseAccountWithAddress(address))
		balances = append(balances, bank.Balance{
			Address: address.String(), Coins: sdk.NewCoins(sdk.NewInt64Coin(denom, 1_000_000_000)),
		})
		info.Nodes[i] = nodeInfo{ID: string(nodeKey.ID()), Address: address.String()}
		keys[i] = hex.EncodeToString(key.Key)
	}

	valSet := cmttypes.NewValidatorSet(validators)
	appGenesis := buildGenesis(app, valSet, accounts, balances)
	params := genesis.ConsensusParams.ToProto()
	must(app.InitChain(&abci.RequestInitChain{
		ChainId: chainID, Time: seedTime, InitialHeight: seedHeight,
		ConsensusParams: &params, Validators: cmttypes.TM2PB.ValidatorUpdates(valSet),
		AppStateBytes: must(json.Marshal(appGenesis)),
	}))
	seedHeader := cmtproto.Header{ChainID: chainID, Height: seedHeight, Time: seedTime}
	if withPools {
		info.Pools = setupPools(app, seedHeader)
	}
	response := must(app.FinalizeBlock(&abci.RequestFinalizeBlock{
		Height: seedHeight, Time: seedTime,
		NextValidatorsHash: valSet.Hash(), ProposerAddress: valSet.Proposer.Address,
	}))
	if len(response.ValidatorUpdates) != 0 {
		fail("seed block unexpectedly changed the validator set")
	}
	must(app.Commit())
	commit := app.LastCommitID()
	if commit.Version != seedHeight || len(commit.Hash) != 32 || !bytes.Equal(commit.Hash, response.AppHash) {
		fail("invalid seed commit at %d with hash %X", commit.Version, commit.Hash)
	}
	genesis.AppHash = commit.Hash

	ctx := app.NewUncachedContext(false, seedHeader)
	for i, account := range accounts {
		info.Nodes[i].AccountNumber = app.AccountKeeper.GetAccount(ctx, account.GetAddress()).GetAccountNumber()
	}
	exportSnapshot(app.SnapshotManager(), chunkStore, filepath.Join(seed, "snapshot"))
	check(app.Close())

	check(genesis.ValidateAndComplete())
	check(genesis.SaveAs(filepath.Join(dir, "genesis.json")))
	for i := range nodeCount {
		cfg := nodeConfig(filepath.Join(dir, strconv.Itoa(i)))
		check(genesis.SaveAs(cfg.GenesisFile()))
		if i >= 2 {
			seedDB := filepath.Join(seed, "data", "application.db")
			check(os.CopyFS(filepath.Join(cfg.DBDir(), "application.db"), os.DirFS(seedDB)))
			saveCometState(cfg, genesis)
		}
	}
	writeJSON(filepath.Join(dir, "nodes.json"), info, 0o600)
	writeJSON(filepath.Join(dir, "keys.json"), keys, 0o600)
	fmt.Printf("seed height %d, app hash %X, first consensus height %d\n", seedHeight, commit.Hash, initialHeight)
}

func buildGenesis(app *osmo.OsmosisApp, validators *cmttypes.ValidatorSet, accounts []auth.GenesisAccount, balances []bank.Balance) osmo.GenesisState {
	cdc := app.AppCodec()
	genesis := must(sims.GenesisStateWithValSet(cdc, osmo.NewDefaultGenesisState(), validators, accounts, balances...))
	var stakingState staking.GenesisState
	cdc.MustUnmarshalJSON(genesis[staking.ModuleName], &stakingState)
	stakingState.Params.BondDenom = denom
	genesis[staking.ModuleName] = cdc.MustMarshalJSON(&stakingState)

	// Prebonded genesis validators have no bonding hook to create signing info.
	slashingState := slashing.DefaultGenesisState()
	for _, validator := range validators.Validators {
		address := sdk.ConsAddress(validator.Address)
		slashingState.SigningInfos = append(slashingState.SigningInfos, slashing.SigningInfo{
			Address:              address.String(),
			ValidatorSigningInfo: slashing.NewValidatorSigningInfo(address, initialHeight, time.Unix(0, 0).UTC(), false, 0),
		})
	}
	genesis[slashing.ModuleName] = cdc.MustMarshalJSON(slashingState)

	// The SDK helper funds the bonded pool in its default denomination.
	var bankState bank.GenesisState
	cdc.MustUnmarshalJSON(genesis[bank.ModuleName], &bankState)
	pool := auth.NewModuleAddress(staking.BondedPoolName).String()
	for i, balance := range bankState.Balances {
		if balance.Address == pool {
			bonded := bankState.Supply.AmountOf(sdk.DefaultBondDenom)
			bankState.Supply = bankState.Supply.Sub(sdk.NewCoin(sdk.DefaultBondDenom, bonded))
			coin := sdk.NewCoin(denom, bonded)
			bankState.Balances[i].Coins = sdk.NewCoins(coin)
			bankState.Supply = bankState.Supply.Add(coin)
		}
	}
	genesis[bank.ModuleName] = cdc.MustMarshalJSON(&bankState)

	var epochState epochs.GenesisState
	cdc.MustUnmarshalJSON(genesis[epochs.ModuleName], &epochState)
	epochState.Epochs = slices.DeleteFunc(epochState.Epochs, func(epoch epochs.EpochInfo) bool {
		return epoch.Identifier == "hour"
	})
	genesis[epochs.ModuleName] = cdc.MustMarshalJSON(&epochState)

	mintState := mint.DefaultGenesisState()
	mintState.Params.MintDenom = denom
	genesis[mint.ModuleName] = cdc.MustMarshalJSON(mintState)
	poolState := poolincentives.DefaultGenesisState()
	poolState.Params.MintedDenom = denom
	genesis[poolincentives.ModuleName] = cdc.MustMarshalJSON(poolState)
	fees := txfees.DefaultGenesis()
	fees.Basedenom = denom
	genesis[txfees.ModuleName] = cdc.MustMarshalJSON(fees)
	return genesis
}

func exportSnapshot(manager *snapshots.Manager, store *snapshots.Store, directory string) {
	snapshot := must(manager.Create(seedHeight))
	if snapshot.Format != snapshottypes.CurrentFormat || snapshot.Chunks == 0 {
		fail("invalid SDK snapshot at height %d", seedHeight)
	}
	check(os.Rename(filepath.Dir(store.PathChunk(snapshot.Height, snapshot.Format, 0)), directory))
	check(os.WriteFile(filepath.Join(directory, snapshotcli.SnapshotFileName), must(snapshot.Marshal()), 0o600))
}

func saveCometState(cfg *config.Config, genesis *cmttypes.GenesisDoc) {
	state := must(sm.MakeGenesisState(genesis))
	state.LastResultsHash = merkle.HashFromByteSlices(nil)
	state.Version.Consensus.App = genesis.ConsensusParams.Version.App
	stateDB := must(config.DefaultDBProvider(&config.DBContext{ID: "state", Config: cfg}))
	check(sm.NewStore(stateDB, sm.StoreOptions{}).Save(state))
	check(stateDB.Close())
}
