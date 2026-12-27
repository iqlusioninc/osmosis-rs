//! Inspect committed osmosis-1 data from an independently trusted checkpoint.

use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use clap::{Parser, Subcommand};
use osmosis_app::{fees, pools};
use osmosis_verify::CHAIN_ID;
use osmosis_verify::chain::{Config, Follower, Verified, now};
use osmosis_verify::source::Rpc;
use osmosis_verify::state::State;
use serde_json::{Value, json};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    /// HTTPS URL of a CometBFT RPC server with historical state.
    #[arg(long, default_value = "https://rpc.osmosis.zone")]
    rpc: String,
    /// Height of a recent trusted header on osmosis-1.
    #[arg(long, value_parser = clap::value_parser!(i64).range(1..))]
    trust_height: i64,
    /// Hex header hash from an independent trusted source.
    #[arg(long)]
    trust_hash: String,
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
    /// Rebuild the app hash from all v33 store roots at trust-height.
    Stores,
    /// Read a pool and the number of allocated pool IDs at trust-height.
    Pool {
        /// Positive Osmosis pool ID.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        id: u64,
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
    let cli = Cli::parse();
    ensure!(
        cli.rpc.starts_with("https://"),
        "expected an HTTPS RPC endpoint"
    );
    let mut hash = [0; 32];
    hex::decode_to_slice(&cli.trust_hash, &mut hash)
        .context("expected a 32-byte hex header hash")?;
    let rpc = Rpc::new(&cli.rpc, Duration::from_secs(20));
    let mut follower = Follower::new(&rpc, cli.trust_height, &hash, Config::default())?;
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
            return Ok(());
        }
        Command::Stores => {
            let roots = state.roots()?;
            let mut stores = json!({});
            for (name, root) in roots {
                stores[name] = json!(hex::encode_upper(root));
            }
            result["stores"] = stores;
        }
        Command::Pool { id } => {
            result["pool_count"] = json!(pools::count(&state)?);
            result["pool"] = serde_json::to_value(pools::pool(&state, id)?)?;
        }
        Command::Fee {
            token_in,
            token_out,
            amount,
            exact_out,
        } => {
            let rate = fees::trading_pair_fee(&state, &token_in, &token_out)?;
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

#[cfg(test)]
mod tests {
    use super::*;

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
