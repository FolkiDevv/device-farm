//! `farm`: the owner's CLI for the device farm.
//!
//! Shows the nodes and overrides their schedules for a limited time
//! (`farm node pause`, `farm node open`) through the broker's owner API.
//! The broker's address comes from `FARM_URL` and the owner token from
//! `FARM_OWNER_TOKEN` (or a file named by `FARM_OWNER_TOKEN_FILE`);
//! `FARM_CA_FILE` adds a private CA to the trusted ones. Agents never get
//! this tool or that token.

use std::process::ExitCode;

use anyhow::{Context as _, bail};
use clap::{Args, Parser, Subcommand};
use farm_cli::{Client, OpenUntil, Pause, check_duration, parse_time, render_nodes};
use jiff::Timestamp;
use jiff::tz::TimeZone;

const ABOUT: &str =
    "The farm owner's tool: see the nodes, pause them or open them outside their schedule.";
const LONG_ABOUT: &str = "The farm owner's tool: see the nodes, pause them or open them outside their schedule.

Needs FARM_URL (the broker, such as https://farm.example.com) and FARM_OWNER_TOKEN (or FARM_OWNER_TOKEN_FILE); FARM_CA_FILE names a PEM file of CA certificates to trust besides the system's, for a broker with a private CA. Times are local to this machine: 23:00 (the next time the clock shows it), 2026-05-01 23:00, or RFC 3339. Durations: 30m, 2h, 1h 30m.";

/// The command line; `--help` shows `ABOUT` and `LONG_ABOUT`.
#[derive(Debug, Parser)]
#[command(name = "farm", version, about = ABOUT, long_about = LONG_ABOUT)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Show every node: up, open, who decides, next change.
    Nodes {
        /// Print the broker's JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Pause, open or resume one node.
    Node {
        #[command(subcommand)]
        action: NodeAction,
    },
}

#[derive(Debug, Subcommand)]
enum NodeAction {
    /// Close a node now, for a while: no new devices; running ones end
    /// after the grace unless --keep-leases.
    Pause {
        /// Node name, as listed by "farm nodes".
        node: String,
        #[command(flatten)]
        end: End,
        /// Why, shown to agents.
        #[arg(long)]
        reason: Option<String>,
        /// How long running devices may continue (default: the broker's),
        /// never past the end the schedule gives them.
        #[arg(long, value_parser = check_duration)]
        grace: Option<String>,
        /// Leave running devices until their own end or the end the
        /// schedule gives them, whichever comes first.
        #[arg(long)]
        keep_leases: bool,
    },
    /// Open a node outside its schedule until a time; then the schedule
    /// applies again.
    Open {
        /// Node name, as listed by "farm nodes".
        node: String,
        #[command(flatten)]
        end: End,
    },
    /// Drop a pause or an opening early: the node follows its schedule.
    Resume {
        /// Node name, as listed by "farm nodes".
        node: String,
    },
}

/// When a manual command ends: exactly one of the two.
#[derive(Debug, Args)]
#[group(required = true, multiple = false)]
struct End {
    /// For this long from now, such as 2h.
    #[arg(long = "for", value_name = "DURATION", value_parser = check_duration)]
    for_: Option<String>,
    /// Until this time, such as 23:00.
    #[arg(long, value_name = "TIME")]
    until: Option<String>,
}

fn env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn client() -> anyhow::Result<Client> {
    let url = env("FARM_URL").context("set FARM_URL to the broker's address")?;
    let token = if let Some(token) = env("FARM_OWNER_TOKEN") {
        token
    } else {
        let path = env("FARM_OWNER_TOKEN_FILE")
            .context("set FARM_OWNER_TOKEN or FARM_OWNER_TOKEN_FILE")?;
        std::fs::read_to_string(&path)
            .with_context(|| format!("cannot read FARM_OWNER_TOKEN_FILE {path}"))?
    };
    let ca = env("FARM_CA_FILE")
        .map(|path| {
            std::fs::read(&path).with_context(|| format!("cannot read FARM_CA_FILE {path}"))
        })
        .transpose()?;
    Ok(Client::with_roots(&url, &token, ca.as_deref())?)
}

fn until(raw: &str, now: Timestamp, tz: &TimeZone) -> anyhow::Result<Timestamp> {
    parse_time(raw, now, tz).map_err(anyhow::Error::msg)
}

async fn run(cli: Cli) -> anyhow::Result<String> {
    let client = client()?;
    let tz = TimeZone::system();
    let now = Timestamp::now();
    let (status, only) = match cli.command {
        Command::Nodes { json } => {
            let status = client.status().await?;
            if json {
                return Ok(format!("{status:#}\n"));
            }
            (status, None)
        }
        Command::Node { action } => match action {
            NodeAction::Pause {
                node,
                end,
                reason,
                grace,
                keep_leases,
            } => {
                let pause = Pause {
                    until: end
                        .until
                        .as_deref()
                        .map(|raw| until(raw, now, &tz))
                        .transpose()?,
                    for_: end.for_,
                    reason,
                    grace,
                    keep_leases,
                };
                (client.pause(&node, &pause).await?, Some(node))
            }
            NodeAction::Open { node, end } => {
                let open = match (end.for_, end.until) {
                    (Some(duration), _) => OpenUntil::For(duration),
                    (None, Some(raw)) => OpenUntil::Until(until(&raw, now, &tz)?),
                    (None, None) => bail!("give --for or --until"),
                };
                (client.open(&node, &open).await?, Some(node))
            }
            NodeAction::Resume { node } => (client.resume(&node).await?, Some(node)),
        },
    };
    Ok(render_nodes(
        &status,
        only.as_deref(),
        Timestamp::now(),
        &tz,
    ))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli).await {
        Ok(output) => {
            #[expect(clippy::print_stdout, reason = "the CLI's output")]
            {
                print!("{output}");
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            #[expect(clippy::print_stderr, reason = "the CLI's error report")]
            {
                eprintln!("farm: {error:#}");
            }
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory as _;

    use super::*;

    #[test]
    fn command_line_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn pause_and_open_need_an_end() {
        Cli::try_parse_from(["farm", "node", "pause", "node-a"]).unwrap_err();
        Cli::try_parse_from(["farm", "node", "open", "node-a"]).unwrap_err();
        Cli::try_parse_from([
            "farm", "node", "open", "node-a", "--for", "1h", "--until", "23:00",
        ])
        .unwrap_err();
        Cli::try_parse_from(["farm", "node", "pause", "node-a", "--for", "soon"]).unwrap_err();
        let parsed =
            Cli::try_parse_from(["farm", "node", "pause", "node-a", "--for", "2h"]).unwrap();
        assert!(matches!(
            parsed.command,
            Command::Node {
                action: NodeAction::Pause { ref node, .. }
            } if node == "node-a"
        ));
        Cli::try_parse_from(["farm", "node", "open", "node-a", "--until", "23:00"]).unwrap();
        Cli::try_parse_from(["farm", "nodes"]).unwrap();
    }
}
