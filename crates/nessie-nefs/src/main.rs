//! `nefs`: a volume as a plain local folder.

#![forbid(unsafe_code)]

use clap::{Parser, Subcommand};
use nessie_nefs::{Copy, Error, Remote, Report, Status};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[derive(Parser)]
#[command(
    name = "nefs",
    version,
    about = "Keeps a nessie-store volume as a plain local folder"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Fetch a volume into an empty folder.
    Clone {
        /// The server, as `ssh` knows it: a host, or LOGIN@HOST.
        host: String,
        /// The volume.
        volume: String,
        /// The folder. It is made if it does not exist.
        folder: PathBuf,
        /// What to call this copy on the server.
        #[arg(long, default_value = "laptop")]
        name: String,
        /// The `ssh` program and its options, such as "ssh -p 2222". What is in
        /// `~/.ssh/config` need not be repeated.
        #[arg(long, default_value = "ssh")]
        ssh: String,
    },
    /// Send what changed here, and fetch what changed on the server.
    Sync {
        /// The folder.
        #[arg(default_value = ".")]
        folder: PathBuf,
    },
    /// Sync again and again, until stopped.
    Watch {
        /// The folder.
        #[arg(default_value = ".")]
        folder: PathBuf,
        /// Seconds between two passes.
        #[arg(long, default_value_t = 10)]
        every: u64,
    },
    /// Say what waits to be sent, without asking the server.
    Status {
        /// The folder.
        #[arg(default_value = ".")]
        folder: PathBuf,
        /// For a program.
        #[arg(long)]
        json: bool,
    },
}

/// How long `watch` leaves a file alone after a write.
const QUIET: Duration = Duration::from_secs(2);

fn main() -> ExitCode {
    match run(Cli::parse().cmd) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("nefs: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(cmd: Cmd) -> Result<(), Error> {
    match cmd {
        Cmd::Clone {
            host,
            volume,
            folder,
            name,
            ssh,
        } => {
            let remote = Remote {
                ssh: ssh.split_whitespace().map(str::to_owned).collect(),
                host,
                volume,
                copy: name,
            };
            let report = Copy::create(remote, &folder)?.sync(Duration::ZERO)?;
            println!("{} file(s) fetched", report.received);
        }
        Cmd::Sync { folder } => say(&Copy::open(&folder)?.sync(Duration::ZERO)?),
        Cmd::Watch { folder, every } => {
            let mut copy = Copy::open(&folder)?;
            let mut trouble = None;
            loop {
                match copy.sync(QUIET) {
                    Ok(report) => {
                        if trouble.take().is_some() {
                            println!("connected again");
                        }
                        if report != Report::default() {
                            say(&report);
                        }
                    }
                    // Say it once, not with every pass of a week offline.
                    Err(e) => {
                        let e = e.to_string();
                        if trouble.as_ref() != Some(&e) {
                            eprintln!("nefs: {e}");
                            trouble = Some(e);
                        }
                    }
                }
                std::thread::sleep(Duration::from_secs(every));
            }
        }
        Cmd::Status { folder, json } => {
            let status = Status::of(&folder)?;
            if json {
                let text = serde_json::to_string_pretty(&status).map_err(std::io::Error::from)?;
                println!("{text}");
            } else {
                show(&status);
            }
        }
    }
    Ok(())
}

fn say(report: &Report) {
    println!(
        "{} file(s) changed here, {} change(s) landed, {} file(s) received, {} change(s) waiting",
        report.captured, report.landed, report.received, report.waiting
    );
}

fn show(status: &Status) {
    let remote = &status.remote;
    println!("{} on {}, as {}", remote.volume, remote.host, remote.copy);
    match status.synced {
        Some(at) => println!("last in step with the server {}", ago(at)),
        None => println!("never in step with the server yet"),
    }
    if let Some(trouble) = &status.trouble {
        println!("the last try failed: {trouble}");
    }
    match status.waiting_since {
        Some(at) => println!(
            "{} change(s) not on the server's trunk yet, the oldest made {}",
            status.waiting,
            ago(at)
        ),
        None => println!("no changes waiting"),
    }
    let list = |title: &str, names: &mut dyn Iterator<Item = String>| {
        let mut names = names.peekable();
        if names.peek().is_some() {
            println!("{title}:");
        }
        for name in names {
            println!("  {name}");
        }
    };
    list(
        "changed since the last pass",
        &mut status.changed.iter().cloned(),
    );
    list(
        "not here, because something else has their place",
        &mut status.in_the_way.iter().cloned(),
    );
    list(
        "cannot be sent",
        &mut status
            .left_out
            .iter()
            .map(|(name, why)| format!("{name}: {why}")),
    );
}

fn ago(at: i64) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let seconds = now.map_or(0, |now| now.as_secs().cast_signed()) - at;
    match seconds {
        ..120 => format!("{} second(s) ago", seconds.max(0)),
        120..7200 => format!("{} minutes ago", seconds / 60),
        7200..172_800 => format!("{} hours ago", seconds / 3600),
        _ => format!("{} days ago", seconds / 86_400),
    }
}
