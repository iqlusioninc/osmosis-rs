// Build from an Osmosis v33.0.0 checkout so its go.mod selects the SDK forks:
//
//	go build -o /path/to/mixed /path/to/osmosis-rs/crates/osmosis-rs/testdata/mixed/*.go
//
// Commands only use the local fixture chain and loopback addresses.
package main

import (
	"context"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"net"
	"net/netip"
	"os"
	"os/signal"
	"path/filepath"
	"strconv"
	"strings"
	"syscall"
	"time"

	"cosmossdk.io/log"
	pruning "cosmossdk.io/store/pruning/types"
	"cosmossdk.io/store/snapshots"
	snapshottypes "cosmossdk.io/store/snapshots/types"
	"github.com/cometbft/cometbft/config"
	cmtlog "github.com/cometbft/cometbft/libs/log"
	cmtnode "github.com/cometbft/cometbft/node"
	"github.com/cometbft/cometbft/p2p"
	"github.com/cometbft/cometbft/privval"
	"github.com/cometbft/cometbft/proxy"
	cmttypes "github.com/cometbft/cometbft/types"
	"github.com/cosmos/cosmos-db"
	"github.com/cosmos/cosmos-sdk/baseapp"
	"github.com/cosmos/cosmos-sdk/server"
	"github.com/cosmos/cosmos-sdk/testutil/sims"
	osmo "github.com/osmosis-labs/osmosis/v33/app"
)

const (
	chainID       = "osmosis-rs-local-1"
	denom         = "uosmo"
	nodeCount     = 4
	seedHeight    = 1
	initialHeight = seedHeight + 1
	minGasPrices  = "0.0025uosmo"
)

type fixture struct {
	Pools         []uint64            `json:"pools,omitempty"`
	ChainID       string              `json:"chain_id"`
	InitialHeight int64               `json:"initial_height"`
	Nodes         [nodeCount]nodeInfo `json:"nodes"`
}

type nodeInfo struct {
	ID            string `json:"id"`
	Address       string `json:"address"`
	AccountNumber uint64 `json:"account_number"`
}

// Fixture generation stops at the first failure. Never reuse a partial fixture.
func must[T any](value T, err error) T {
	check(err)
	return value
}

func check(err error) {
	if err != nil {
		fail("%v", err)
	}
}

func fail(format string, args ...any) {
	fmt.Fprintln(os.Stderr, "mixed:", fmt.Sprintf(format, args...))
	os.Exit(1)
}

func main() {
	if len(os.Args) < 2 {
		fail("expected init, start, or send")
	}
	switch os.Args[1] {
	case "init":
		flags := flag.NewFlagSet("init", flag.ExitOnError)
		dir := flags.String("dir", "", "new absolute fixture directory")
		pools := flags.Bool("pools", false, "seed two concentrated-liquidity pools")
		check(flags.Parse(os.Args[2:]))
		requireDir(*dir)
		initFixture(*dir, *pools)
	case "start":
		flags := flag.NewFlagSet("start", flag.ExitOnError)
		dir := flags.String("home", "", "absolute path to prepared Go validator home")
		listen := flags.String("listen", "", "P2P address, tcp://127.0.0.1:<port>")
		rpc := flags.String("rpc", "", "RPC address, tcp://127.0.0.1:<port>")
		peers := flags.String("peers", "", "comma-separated node IDs and loopback addresses")
		check(flags.Parse(os.Args[2:]))
		requireDir(*dir)
		check(startNode(*dir, *listen, *rpc, *peers))
	case "send":
		send(os.Args[2:])
	default:
		fail("unknown command %q", os.Args[1])
	}
}

func requireDir(dir string) {
	if !filepath.IsAbs(dir) {
		fail("expected an absolute directory, got %q", dir)
	}
}

func requireLoopback(address string) error {
	host, port, err := net.SplitHostPort(address)
	if err != nil {
		return err
	}
	ip, err := netip.ParseAddr(host)
	if err != nil || !ip.IsLoopback() {
		return fmt.Errorf("expected a numeric loopback address, got %q", address)
	}
	number, err := strconv.ParseUint(port, 10, 16)
	if err != nil || number == 0 {
		return fmt.Errorf("invalid port in %q", address)
	}
	return nil
}

func writeJSON(name string, value any, mode os.FileMode) {
	data := must(json.MarshalIndent(value, "", "  "))
	check(os.WriteFile(name, append(data, '\n'), mode))
}

func openApp(home string, logger log.Logger, snapshotStore *snapshots.Store) *osmo.OsmosisApp {
	db := must(db.NewGoLevelDB("application", filepath.Join(home, "data"), nil))
	options := []func(*baseapp.BaseApp){
		baseapp.SetChainID(chainID),
		baseapp.SetMinGasPrices(minGasPrices),
		baseapp.SetPruning(pruning.NewPruningOptions(pruning.PruningNothing)),
	}
	if snapshotStore != nil {
		options = append(options, baseapp.SetSnapshot(snapshotStore, snapshottypes.NewSnapshotOptions(0, 0)))
	}
	return osmo.NewOsmosisApp(logger, db, nil, true, nil, home,
		sims.NewAppOptionsWithFlagHome(home), osmo.EmptyWasmOpts, options...)
}

func nodeConfig(home string) *config.Config {
	cfg := config.DefaultConfig()
	cfg.SetRoot(home)
	cfg.Moniker = "mixed-" + filepath.Base(home)
	cfg.P2P.AllowDuplicateIP = true
	cfg.P2P.AddrBookStrict = false
	cfg.P2P.PexReactor = false
	cfg.Consensus.TimeoutCommit = time.Second
	return cfg
}

func startNode(home, listen, rpc, peers string) (err error) {
	for _, address := range []string{listen, rpc} {
		host, ok := strings.CutPrefix(address, "tcp://")
		if !ok {
			return fmt.Errorf("expected tcp:// loopback address, got %q", address)
		}
		if err := requireLoopback(host); err != nil {
			return err
		}
	}
	if peers != "" {
		for _, peer := range strings.Split(peers, ",") {
			_, host, ok := strings.Cut(peer, "@")
			if !ok {
				return fmt.Errorf("invalid peer %q", peer)
			}
			if err := requireLoopback(host); err != nil {
				return err
			}
		}
	}

	cfg := nodeConfig(home)
	cfg.P2P.ListenAddress, cfg.RPC.ListenAddress, cfg.P2P.PersistentPeers = listen, rpc, peers
	genesis := must(cmttypes.GenesisDocFromFile(cfg.GenesisFile()))
	if genesis.ChainID != chainID || genesis.InitialHeight != initialHeight {
		return fmt.Errorf("expected fixture chain %s at initial height %d", chainID, initialHeight)
	}

	signer := privval.LoadFilePV(cfg.PrivValidatorKeyFile(), cfg.PrivValidatorStateFile())
	key := must(p2p.LoadNodeKey(cfg.NodeKeyFile()))
	app := openApp(home, log.NewLogger(os.Stderr, log.FilterOption(must(log.ParseLogLevel("warn")))), nil)
	defer func() { err = errors.Join(err, app.Close()) }()
	if app.LastBlockHeight() < seedHeight {
		return fmt.Errorf("missing imported Osmosis state in %s", home)
	}

	ctx, cancel := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer cancel()
	logger := cmtlog.NewFilter(cmtlog.NewTMLogger(cmtlog.NewSyncWriter(os.Stderr)), cmtlog.AllowError())
	node, err := cmtnode.NewNodeWithContext(ctx, cfg, signer, key, proxy.NewLocalClientCreator(server.NewCometABCIWrapper(app)),
		cmtnode.DefaultGenesisDocProviderFunc(cfg), config.DefaultDBProvider,
		cmtnode.DefaultMetricsProvider(cfg.Instrumentation), logger)
	if err != nil {
		return err
	}
	if err := node.Start(); err != nil {
		return err
	}
	<-ctx.Done()
	return node.Stop()
}
