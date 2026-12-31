//! Inspect committed osmosis-1 data from an independently trusted checkpoint.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use clap::{Parser, Subcommand};
use osmosis_app::{bank, fees, pools};
use osmosis_state::{Local, View};
use osmosis_verify::CHAIN_ID;
use osmosis_verify::chain::{Config, Follower, Verified, now};
use osmosis_verify::source::{Paced, Rpc};
use osmosis_verify::state::State;
use serde_json::{Value, json};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// Read from a restored local database without contacting a server.
    #[arg(long, conflicts_with_all = ["trust_hash", "trust_height", "rpc", "rpc_interval_ms"])]
    state: Option<PathBuf>,
    /// HTTPS URL of a CometBFT RPC server with historical state.
    #[arg(long)]
    rpc: Option<String>,
    /// Minimum milliseconds between RPC requests. Omit for immediate reads.
    #[arg(long)]
    rpc_interval_ms: Option<u32>,
    /// Height of a recent trusted header on osmosis-1.
    #[arg(long, required_unless_present = "state", value_parser = clap::value_parser!(i64).range(1..))]
    trust_height: Option<i64>,
    /// Hex header hash from an independent trusted source.
    #[arg(long, required_unless_present = "state")]
    trust_hash: Option<String>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Verify consecutive blocks starting at trust-height + 1.
    Follow {
        /// Number of blocks to fetch and check.
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=1000))]
        blocks: u32,
    },
    /// Export the latest committed height of --state as an unpacked SDK snapshot.
    Export {
        /// New directory for the descriptor and numbered chunks.
        #[arg(long)]
        output: PathBuf,
    },
    /// Import an SDK snapshot at trust-height into a new database.
    Restore {
        /// An osmosisd snapshots dump .tar.gz file or its unpacked directory.
        #[arg(long)]
        snapshot: PathBuf,
        /// New directory for the verified IAVL database and Wasm binaries.
        #[arg(long)]
        output: PathBuf,
    },
    /// Execute finalized blocks and check each resulting root against its signed successor.
    Replay {
        /// Local database retaining the trusted height. Commits require the latest height.
        #[arg(long)]
        database: PathBuf,
        /// Extend the latest state after each block's results and app hash match.
        #[arg(long)]
        commit: bool,
        /// Include each proposed IAVL root on stderr for diagnosis.
        #[arg(long)]
        trace_roots: bool,
        /// Number of consecutive blocks. Multiple blocks require --commit.
        #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u32).range(1..=1000))]
        blocks: u32,
    },
    /// Rebuild the app hash from all v33 store roots.
    Stores,
    /// Read one account or contract balance at the verified state height.
    Balance {
        /// Lowercase osmo address.
        #[arg(long)]
        address: String,
        /// Base denomination, for example uosmo.
        #[arg(long)]
        denom: String,
        /// Include the amount available after vesting restrictions.
        #[arg(long)]
        spendable: bool,
    },
    /// Total bank supply of a base denomination at the verified height.
    Supply {
        /// Base denomination, for example uosmo.
        #[arg(long)]
        denom: String,
    },
    /// Read a pool and the number of allocated pool IDs.
    Pool {
        /// Positive Osmosis pool ID.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        id: u64,
    },
    /// Quote one native pool for a non-exempt sender.
    Quote {
        /// Balancer, Stableswap or concentrated liquidity pool ID.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        id: u64,
        /// Input token base denomination.
        #[arg(long)]
        token_in: String,
        /// Output token base denomination.
        #[arg(long)]
        token_out: String,
        /// Gross input or, with --exact-out, desired output in base units.
        #[arg(long, value_parser = amount)]
        amount: fees::Int,
        /// Treat amount as the desired output.
        #[arg(long)]
        exact_out: bool,
    },
    /// Estimate a route through up to eight distinct native pools.
    Route {
        /// Initial input token denomination.
        #[arg(long)]
        token_in: String,
        /// Pool ID and output denomination. Repeat in trading order.
        #[arg(long="hop", required=true, value_name="ID:DENOM",value_parser=hop)]
        hops: Vec<pools::Hop>,
        /// Initial gross input or, with --exact-out, the final output.
        #[arg(long,value_parser=amount)]
        amount: fees::Int,
        /// Determine required input for the requested output.
        #[arg(long)]
        exact_out: bool,
    },
    /// Run a local read-only CosmWasm smart query.
    #[cfg(feature = "wasm-runtime")]
    Smart {
        /// Osmosis contract address.
        #[arg(long)]
        contract: String,
        /// Contract-specific JSON query.
        #[arg(long)]
        msg: String,
    },
    /// Calculate the input-token taker fee for a non-exempt sender.
    Fee {
        /// Input token base denomination.
        #[arg(long)]
        token_in: String,
        /// Output token base denomination.
        #[arg(long)]
        token_out: String,
        /// Integer input amount in base units.
        #[arg(long, value_parser = amount)]
        amount: fees::Int,
        /// Treat amount as the net input the pool must receive.
        #[arg(long)]
        exact_out: bool,
    },
}

fn hop(raw: &str) -> Result<pools::Hop> {
    let (id, denom) = raw.split_once(':').context("expected ID:DENOM")?;
    let pool_id = id.parse::<u64>().context("invalid pool ID")?;
    ensure!(pool_id != 0, "pool IDs start at one");
    ensure!(
        (3..=128).contains(&denom.len()),
        "invalid output denomination length"
    );
    Ok(pools::Hop {
        pool_id,
        token_out: denom.to_owned(),
    })
}

fn trade_kind(exact_out: bool) -> pools::Kind {
    if exact_out {
        pools::Kind::ExactOut
    } else {
        pools::Kind::ExactIn
    }
}

fn amount(s: &str) -> Result<fees::Int> {
    ensure!(
        (1..=78).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()),
        "expected 1 to 78 decimal digits"
    );
    // The SDK parser gives a leading zero special meaning. CLI input is decimal.
    let digits = s.trim_start_matches('0');
    Ok(if digits.is_empty() {
        fees::Int::zero()
    } else {
        digits.parse()?
    })
}

fn summary(block: &Verified) -> Value {
    json!({
        "chain_id": CHAIN_ID,
        "height": block.height(),
        "hash": hex::encode_upper(&block.hash),
        "app_hash": hex::encode_upper(block.app_hash()),
        "txs": block.txs,
    })
}

fn main() -> Result<()> {
    run(Cli::parse())
}

fn run(cli: Cli) -> Result<()> {
    if let Some(path) = cli.state {
        let local = Local::open(&path)?;
        let commit = local.commit_id()?;
        let result = json!({
            "chain_id": CHAIN_ID, "state_height": commit.version,
            "app_hash": hex::encode_upper(commit.hash),
        });
        if let Command::Export { output } = &cli.command {
            let export = local.export(&path, output, &std::sync::atomic::AtomicBool::new(false))?;
            let mut result = result;
            result["snapshot_format"] = json!(export.format);
            result["snapshot_hash"] = json!(hex::encode_upper(export.hash));
            result["chunks"] = json!(export.chunks);
            println!("{result}");
            return Ok(());
        }
        #[cfg(feature = "wasm-runtime")]
        if let Command::Smart { contract, msg } = &cli.command {
            let response = osmosis_app::wasm::smart_query(&local, &path, contract, msg.as_bytes())?;
            let mut result = result;
            result["contract"] = json!(contract);
            result["response"] = serde_json::from_slice(&response)?;
            println!("{result}");
            return Ok(());
        }
        return query(&local, cli.command, result);
    }
    ensure!(
        !matches!(cli.command, Command::Export { .. }),
        "export requires --state"
    );
    let endpoint = cli.rpc.as_deref().unwrap_or("https://rpc.osmosis.zone");
    ensure!(
        endpoint.starts_with("https://"),
        "expected an HTTPS RPC endpoint"
    );
    let height = cli.trust_height.context("missing trusted height")?;
    let mut hash = [0; 32];
    hex::decode_to_slice(cli.trust_hash.context("missing trusted hash")?, &mut hash)
        .context("expected a 32-byte hex header hash")?;
    let rpc = Paced::new(
        Rpc::new(endpoint, Duration::from_secs(20)),
        Duration::from_millis(u64::from(cli.rpc_interval_ms.unwrap_or_default())),
    );
    let mut follower = if matches!(&cli.command, Command::Replay { .. }) {
        Follower::for_replay(&rpc, height, &hash, Config::default())?
    } else {
        Follower::new(&rpc, height, &hash, Config::default())?
    };
    let block = follower.advance(&rpc, now())?;
    let state = State::new(&rpc, &block);
    let mut result = summary(&block);
    result["state_height"] = json!(state.height());
    match cli.command {
        Command::Follow { blocks } => {
            println!("{}", summary(&block));
            for _ in 1..blocks {
                println!("{}", summary(&follower.advance(&rpc, now())?));
            }
        }
        Command::Restore { snapshot, output } => {
            let restored =
                osmosis_state::restore(&snapshot, state.height(), block.app_hash(), &output)?;
            result["nodes"] = json!(restored.nodes);
            result["codes"] = json!(restored.codes);
            println!("{result}");
        }
        Command::Replay {
            database,
            commit,
            blocks,
            trace_roots,
        } => {
            ensure!(commit || blocks == 1, "multiple blocks require --commit");
            let mut local = Local::open(&database)?;
            let mut current = block;
            for _ in 0..blocks {
                let height = current.height();
                let parent = height - 1;
                let prior = local.commit_id()?;
                let retained = if !commit && parent < prior.version {
                    Some(local.retained(parent, current.app_hash())?)
                } else {
                    ensure!(
                        prior.version == parent && prior.hash == current.app_hash(),
                        "database must match the verified parent state at {parent}"
                    );
                    None
                };
                let source = retained.as_ref().map_or(&local, |old| old.view());
                let transition = osmosis_app::replay::execute_with_validators(
                    source,
                    current.block(),
                    current.previous_validators(),
                    follower.trusted_validators(),
                    cfg!(feature = "wasm-runtime").then_some(database.as_path()),
                );
                let transition =
                    transition.with_context(|| format!("executing block {}", current.height()))?;
                let next = follower.advance(&rpc, now())?;
                transition.check_results(next.previous_results())?;
                let hash = if let Some(mut old) = retained {
                    let preview = old.preview(&transition.changes)?;
                    checked_root(
                        height,
                        preview.hash()?,
                        next.app_hash(),
                        preview.view(),
                        trace_roots,
                    )?
                } else {
                    let candidate =
                        local.prepare(height, current.app_hash(), &transition.changes)?;
                    let hash = checked_root(
                        height,
                        candidate.hash()?,
                        next.app_hash(),
                        candidate.view(),
                        trace_roots,
                    )?;
                    if commit {
                        candidate.commit(next.app_hash())?;
                    }
                    hash
                };
                let mut report = summary(&current);
                report["parent_app_hash"] = json!(hex::encode_upper(current.app_hash()));
                report["app_hash"] = json!(hex::encode_upper(hash));
                report["metered_txs"] = json!(transition.metered_txs());
                report["writes"] = json!(transition.changes.iter().count());
                report["verified_by_height"] = json!(next.height());
                report["committed"] = json!(commit);
                println!("{report}");
                current = next;
            }
        }
        command => return query(&state, command, result),
    }
    Ok(())
}

fn checked_root(
    height: i64,
    hash: [u8; 32],
    expected: &[u8],
    proposed: &impl View,
    trace_roots: bool,
) -> Result<[u8; 32]> {
    if trace_roots {
        for (name, root) in proposed.roots()? {
            eprintln!("{height} {name} {}", hex::encode_upper(root));
        }
    }
    ensure!(
        hash == expected,
        "app hash mismatch at {height}: computed {}, expected {}",
        hex::encode_upper(hash),
        hex::encode_upper(expected)
    );
    Ok(hash)
}

fn query(state: &impl View, command: Command, mut result: Value) -> Result<()> {
    match command {
        Command::Export { .. } => anyhow::bail!("export requires --state"),
        Command::Follow { .. } | Command::Restore { .. } | Command::Replay { .. } => {
            anyhow::bail!("this command requires a trusted RPC checkpoint")
        }
        #[cfg(feature = "wasm-runtime")]
        Command::Smart { .. } => anyhow::bail!("smart queries require --state"),
        Command::Stores => {
            let roots = state.roots()?;
            let mut stores = json!({});
            for (name, root) in roots {
                stores[name] = json!(hex::encode_upper(root));
            }
            result["stores"] = stores;
        }
        Command::Balance {
            address,
            denom,
            spendable,
        } => {
            let amount = if spendable {
                let funds = bank::spendable_balance(state, &address, &denom)?;
                result["spendable"] = json!({"denom":denom, "amount":funds.spendable.to_string()});
                funds.total
            } else {
                bank::balance(state, &address, &denom)?
            };
            result["address"] = json!(address);
            result["balance"] = json!({"denom":denom, "amount":amount.to_string()});
        }
        Command::Supply { denom } => {
            let amount = bank::supply(state, &denom)?;
            result["supply"] = json!({"denom":denom, "amount":amount.to_string()});
        }
        Command::Pool { id } => {
            result["pool_count"] = json!(pools::count(state)?);
            result["pool"] = serde_json::to_value(pools::pool(state, id)?)?;
        }
        Command::Quote {
            id,
            token_in,
            token_out,
            amount,
            exact_out,
        } => {
            let kind = trade_kind(exact_out);
            let quote = pools::quote(state, id, &token_in, &token_out, &amount, kind)?;
            result["quote"] = estimate(id, &token_in, &token_out, &quote);
        }
        Command::Route {
            token_in,
            hops,
            amount,
            exact_out,
        } => {
            let quotes = pools::route(state, &token_in, &hops, &amount, trade_kind(exact_out))?;
            let first = quotes.first().context("missing first hop")?;
            let last = quotes.last().context("missing last hop")?;
            let mut details = Vec::with_capacity(hops.len());
            let mut from = token_in.as_str();
            for (hop, quote) in hops.iter().zip(&quotes) {
                details.push(estimate(hop.pool_id, from, &hop.token_out, quote));
                from = &hop.token_out;
            }
            result["route"] = json!({
                "token_in": token_in,
                "token_out": from,
                "gross_input": first.input().gross.to_string(),
                "output": last.output().to_string(),
                "hops": details,
            });
        }
        Command::Fee {
            token_in,
            token_out,
            amount,
            exact_out,
        } => {
            let rate = fees::trading_pair_fee(state, &token_in, &token_out)?;
            let quote = if exact_out {
                fees::exact_out(&amount, &rate)?
            } else {
                fees::exact_in(&amount, &rate)?
            };
            result["taker_fee"] = json!({
                "token_in": token_in,
                "token_out": token_out,
                "rate": rate.to_string(),
                "gross_input": quote.gross.to_string(),
                "net_input": quote.net.to_string(),
                "fee": quote.fee.to_string(),
            });
        }
    }
    println!("{result}");
    Ok(())
}

fn estimate(id: u64, token_in: &str, token_out: &str, quote: &pools::Estimate) -> Value {
    let mut result = json!({
        "model": quote.model(),
        "pool_id": id,
        "token_in": token_in,
        "token_out": token_out,
        "gross_input": quote.input().gross.to_string(),
        "taker_fee": quote.input().fee.to_string(),
        "net_input": quote.input().net.to_string(),
        "output": quote.output().to_string(),
    });
    match quote {
        pools::Estimate::Concentrated(q) => {
            result["spread"] = json!(q.spread.to_string());
            result["tick"] = json!(q.tick);
            result["sqrt_price"] = json!(q.sqrt_price_decimal());
            result["liquidity"] = json!(q.liquidity.to_string());
            result["ticks_crossed"] = json!(q.ticks_crossed);
        }
        pools::Estimate::Balancer(q) | pools::Estimate::Stableswap(q) => {
            result["spread_factor"] = json!(q.spread_factor.to_string());
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spendable_is_an_opt_in_for_local_and_verified_balances() -> Result<()> {
        let address = "osmo1ykzdxdwpudgy4lew7mpae9cfayk4m9lrzz3kqc";
        for args in [
            vec!["osmo", "--state", "db"],
            vec!["osmo", "--trust-height", "1", "--trust-hash", "test"],
        ] {
            for enabled in [false, true] {
                let mut cmd = args.clone();
                cmd.extend(["balance", "--address", address, "--denom", "uosmo"]);
                if enabled {
                    cmd.push("--spendable");
                }
                let Command::Balance { spendable, .. } = Cli::try_parse_from(cmd)?.command else {
                    anyhow::bail!("expected balance query");
                };
                assert_eq!(spendable, enabled);
            }
        }
        Ok(())
    }

    #[test]
    fn hop_parser_keeps_the_full_denom() -> Result<()> {
        let input = hop("1024:factory/osmo1issuer/test:v2")?;
        assert_eq!(input.pool_id, 1024);
        assert_eq!(input.token_out, "factory/osmo1issuer/test:v2");
        for bad in ["", "1", "0:uosmo", "pool:uion", "1:"] {
            assert!(hop(bad).is_err());
        }
        let parsed = Cli::try_parse_from([
            "osmo",
            "--state",
            "db",
            "route",
            "--token-in",
            "uion",
            "--hop",
            "2:uosmo",
            "--hop",
            "1:ibc/ABC",
            "--amount",
            "123",
            "--exact-out",
        ])?;
        let Command::Route {
            hops, exact_out, ..
        } = parsed.command
        else {
            anyhow::bail!("expected route");
        };
        assert_eq!(hops.len(), 2);
        assert!(exact_out);
        Ok(())
    }

    #[test]
    fn rpc_interval_is_optional_and_remote_only() -> Result<()> {
        let base = ["osmo", "--trust-height", "100", "--trust-hash", "abcd"];
        let parse = |extra: &[&str]| {
            Cli::try_parse_from(
                base.into_iter()
                    .chain(extra.iter().copied())
                    .chain(["stores"]),
            )
        };
        assert!(parse(&[])?.rpc_interval_ms.is_none());
        assert_eq!(
            parse(&["--rpc-interval-ms", "1500"])?.rpc_interval_ms,
            Some(1500)
        );
        assert!(parse(&["--rpc-interval-ms", "-1"]).is_err());
        assert!(parse(&["--rpc-interval-ms", "4294967296"]).is_err());
        Ok(())
    }

    #[test]
    fn cli_selects_one_source_of_state() -> Result<()> {
        let parsed = Cli::try_parse_from(["osmo", "--state", "restored", "stores"])?;
        assert!(parsed.trust_height.is_none());
        assert!(parsed.trust_hash.is_none());
        assert!(parsed.rpc.is_none());
        assert!(Cli::try_parse_from(["osmo", "stores"]).is_err());
        assert!(Cli::try_parse_from(["osmo", "--trust-height", "100", "stores"]).is_err());
        for option in [
            "--rpc",
            "--rpc-interval-ms",
            "--trust-height",
            "--trust-hash",
        ] {
            assert!(
                Cli::try_parse_from(["osmo", "--state", "restored", option, "100", "stores"])
                    .is_err()
            );
        }
        let args = [
            "osmo",
            "--trust-height",
            "100",
            "--trust-hash",
            "abcd",
            "restore",
            "--snapshot",
            "dump",
            "--output",
            "state",
        ];
        assert!(matches!(
            Cli::try_parse_from(args)?.command,
            Command::Restore { .. }
        ));
        Ok(())
    }

    #[test]
    fn export_requires_a_local_database_and_new_destination() -> Result<()> {
        let cli = Cli::try_parse_from(["osmo", "--state", "data", "export", "--output", "dump"])?;
        assert!(
            matches!(cli.command, Command::Export { output } if output == std::path::Path::new("dump"))
        );
        assert!(Cli::try_parse_from(["osmo", "--state", "data", "export"]).is_err());
        let rpc = Cli::try_parse_from([
            "osmo",
            "--trust-height",
            "1",
            "--trust-hash",
            "abcd",
            "export",
            "--output",
            "dump",
        ])?;
        assert_eq!(
            run(rpc).err().context("RPC export succeeded")?.to_string(),
            "export requires --state"
        );
        Ok(())
    }

    #[test]
    fn replay_is_a_single_dry_run_by_default() -> Result<()> {
        let mut args = vec![
            "osmo",
            "--trust-height",
            "1",
            "--trust-hash",
            "01",
            "replay",
            "--database",
            "db",
        ];
        let cli = Cli::try_parse_from(&args)?;
        let Command::Replay {
            blocks,
            commit,
            trace_roots,
            ..
        } = cli.command
        else {
            anyhow::bail!("expected replay");
        };
        assert_eq!(blocks, 1);
        assert!(!commit);
        assert!(!trace_roots);
        args.extend(["--blocks", "0"]);
        assert!(Cli::try_parse_from(&args).is_err());
        Ok(())
    }

    #[test]
    fn decimal_amounts_only() -> Result<()> {
        assert_eq!(amount("010")?, fees::Int::from_u64(10));
        assert_eq!(amount("0")?, fees::Int::zero());
        for invalid in [
            "",
            "-1",
            "+1",
            "0xff",
            "2.5",
            &"9".repeat(78),
            &"0".repeat(79),
        ] {
            assert!(amount(invalid).is_err());
        }
        Ok(())
    }
}
