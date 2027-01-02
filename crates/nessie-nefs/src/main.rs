//! `nefs`: a volume as a plain local folder.

#![forbid(unsafe_code)]

use clap::{Parser, Subcommand};
use nessie_nefs::{Copy, Drive, Error, Remote, Report, Status};
use std::fs::Permissions;
use std::io::Write;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
        /// Do not fetch the files. Prepare the folder for `nefs mount`, which
        /// fetches each when it is read and keeps at most this many gigabytes.
        #[arg(long, value_name = "GB")]
        cache: Option<u64>,
    },
    /// Show a volume that was cloned with `--cache`, until stopped. macOS only.
    Mount {
        /// The folder.
        folder: PathBuf,
        /// Seconds between two looks at the server.
        #[arg(long, default_value_t = 10)]
        every: u64,
    },
    /// Keep a file or a directory of a mounted volume on this computer.
    Pin {
        /// The folder the volume is mounted on.
        folder: PathBuf,
        /// The path in the volume. `/` is all of it.
        path: String,
    },
    /// Undo `pin`.
    Unpin {
        /// The folder the volume is mounted on.
        folder: PathBuf,
        /// The path in the volume.
        path: String,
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

/// How often a mounted volume looks whether something was saved.
const TICK: Duration = Duration::from_secs(1);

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
            cache,
        } => {
            let remote = Remote {
                ssh: ssh.split_whitespace().map(str::to_owned).collect(),
                host,
                volume,
                copy: name,
            };
            if let Some(gigabytes) = cache {
                prepare(&folder)?;
                Drive::create(remote, &folder, gigabytes * 1_000_000_000)?.sync()?;
                println!("ready: nefs mount {}", folder.display());
                return Ok(());
            }
            let report = Copy::create(remote, &folder)?.sync(Duration::ZERO)?;
            println!("{} file(s) fetched", report.received);
        }
        Cmd::Sync { folder } => say(&Copy::open(&folder)?.sync(Duration::ZERO)?),
        Cmd::Watch { folder, every } => {
            let mut copy = Copy::open(&folder)?;
            let mut trouble = None;
            loop {
                tell(copy.sync(QUIET), &mut trouble);
                std::thread::sleep(Duration::from_secs(every));
            }
        }
        Cmd::Mount { folder, every } => mount(&folder, Duration::from_secs(every))?,
        Cmd::Pin { folder, path } => nessie_nefs::pin(&folder, &path, true)?,
        Cmd::Unpin { folder, path } => nessie_nefs::pin(&folder, &path, false)?,
        Cmd::Status { folder, json } => {
            let status = Status::of(&folder)?;
            if json {
                let text = serde_json::to_string_pretty(&status).map_err(std::io::Error::from)?;
                println!("{text}");
            } else {
                // A reader that has seen enough, such as `grep -q`, is no fault.
                let _ = show(&status, &mut std::io::stdout().lock());
            }
        }
    }
    Ok(())
}

/// Say what a pass did, if it did anything. An error is said once, and not with
/// every pass of a week offline.
fn tell(done: Result<Report, Error>, trouble: &mut Option<String>) {
    match done {
        Ok(report) => {
            if trouble.take().is_some() {
                println!("working again");
            }
            if report != Report::default() {
                say(&report);
            }
        }
        Err(e) => {
            let e = e.to_string();
            if trouble.as_ref() != Some(&e) {
                eprintln!("nefs: {e}");
                *trouble = Some(e);
            }
        }
    }
}

/// Make `folder` a place to mount on. While nothing is mounted it is a plain
/// directory, and what somebody saved there would be hidden by the next mount, so
/// nobody can save there.
fn prepare(folder: &Path) -> Result<(), Error> {
    std::fs::create_dir_all(folder)?;
    if std::fs::read_dir(folder)?.next().is_some() {
        let folder = folder.display();
        let why = format!("{folder} is not empty. Move what is in it first");
        return Err(Error::Invalid(why));
    }
    Ok(std::fs::set_permissions(
        folder,
        Permissions::from_mode(0o500),
    )?)
}

/// Serve the volume and have macOS mount it, until this program is stopped.
fn mount(folder: &Path, every: Duration) -> Result<(), Error> {
    if !cfg!(target_os = "macos") {
        let why =
            "only macOS can mount without an administrator. Use `nefs clone` without `--cache`";
        return Err(Error::Invalid(why.to_owned()));
    }
    let folder = std::path::absolute(folder)?;
    let drive = Arc::new(Drive::open(&folder)?);
    // One that a crash left behind answers nothing, and would be in the way.
    unmount(&folder);
    prepare(&folder)?;
    let runtime = tokio::runtime::Runtime::new()?;
    let served = runtime.block_on(nessie_nefs::serve(drive.clone()))?;
    let options = format!(
        "vers=3,tcp,port={0},mountport={0},locallocks,noresvport,soft,intr,timeo=100,retrans=3,\
         rsize=1048576,wsize=1048576,rdirplus,actimeo=2",
        served.port
    );
    let mounted = Command::new("/sbin/mount_nfs")
        .args(["-o", &options, "127.0.0.1:/"])
        .arg(&folder)
        .status()?;
    served.close();
    if !mounted.success() {
        return Err(Error::Invalid(format!("macOS would not mount: {mounted}")));
    }
    println!("mounted on {}", folder.display());

    let (stop, stopped) = mpsc::channel();
    runtime.spawn(async move {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("a signal handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
        // Nobody listens any more only when this is over already.
        let _ = stop.send(());
    });
    // On a thread of its own: a large upload must not keep what is saved
    // meanwhile from being taken in.
    let (go, wanted) = mpsc::channel();
    let sender = drive.clone();
    std::thread::spawn(move || {
        let mut trouble = None;
        loop {
            tell(sender.sync(), &mut trouble);
            if wanted.recv_timeout(every) == Err(mpsc::RecvTimeoutError::Disconnected) {
                return;
            }
        }
    });
    let mut trouble = None;
    while stopped.recv_timeout(TICK) == Err(mpsc::RecvTimeoutError::Timeout) {
        match served
            .settle(TICK)
            .and_then(|()| drive.tick(Instant::now()))
        {
            Ok(saved) => {
                trouble = None;
                if saved {
                    // It ends only with this program.
                    let _ = go.send(());
                }
            }
            e => tell(e.map(|_| Report::default()), &mut trouble),
        }
    }
    unmount(&folder);
    // What was written last is in the spool, and is taken in the next time.
    served.settle(Duration::ZERO)
}

/// Unmount `folder` if an NFS server of this computer is mounted on it.
fn unmount(folder: &Path) {
    let mounts = Command::new("/sbin/mount").output();
    let ours = format!("127.0.0.1:/ on {} (nfs", folder.display());
    if mounts.is_ok_and(|out| String::from_utf8_lossy(&out.stdout).contains(&ours)) {
        // Forced: a program may still have a file open. What it wrote is here.
        let _ = Command::new("/sbin/umount").arg("-f").arg(folder).status();
    }
}

fn say(report: &Report) {
    println!(
        "{} file(s) changed here, {} change(s) landed, {} file(s) received, {} change(s) waiting",
        report.captured, report.landed, report.received, report.waiting
    );
}

fn show(status: &Status, out: &mut impl Write) -> std::io::Result<()> {
    let remote = &status.remote;
    writeln!(
        out,
        "{} on {}, as {}",
        remote.volume, remote.host, remote.copy
    )?;
    match status.synced {
        Some(at) => writeln!(out, "last in step with the server {}", ago(at)),
        None => writeln!(out, "never in step with the server yet"),
    }?;
    if let Some(trouble) = &status.trouble {
        writeln!(out, "the last try failed: {trouble}")?;
    }
    match status.waiting_since {
        Some(at) => writeln!(
            out,
            "{} change(s) not on the server's trunk yet, the oldest made {}",
            status.waiting,
            ago(at)
        ),
        None if status.changed.is_empty() => writeln!(out, "no changes waiting"),
        // They are listed below.
        None => Ok(()),
    }?;
    if let Some(kept) = &status.kept {
        let megabytes = |bytes| bytes / 1_000_000;
        writeln!(
            out,
            "{} MB kept here, of {} MB allowed",
            megabytes(kept.bytes),
            megabytes(kept.budget)
        )?;
        for pin in &kept.pins {
            writeln!(out, "always kept: /{pin}")?;
        }
    }
    let mut list = |title: &str, names: &mut dyn Iterator<Item = String>| {
        let mut names = names.peekable();
        if names.peek().is_some() {
            writeln!(out, "{title}:")?;
        }
        for name in names {
            writeln!(out, "  {name}")?;
        }
        std::io::Result::Ok(())
    };
    list(
        "changed since the last pass, and not sent yet",
        &mut status.changed.iter().cloned(),
    )?;
    list(
        "not here, because something else has their place",
        &mut status.in_the_way.iter().cloned(),
    )?;
    list(
        "cannot be sent",
        &mut status
            .left_out
            .iter()
            .map(|(name, why)| format!("{name}: {why}")),
    )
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

#[cfg(test)]
mod tests {
    use super::*;

    fn told(changed: &[&str]) -> String {
        let status = Status {
            remote: Remote {
                ssh: vec!["ssh".to_owned()],
                host: "host".to_owned(),
                volume: "notes".to_owned(),
                copy: "laptop".to_owned(),
            },
            base: String::new(),
            synced: None,
            trouble: None,
            waiting: 0,
            waiting_since: None,
            changed: changed.iter().map(|&name| name.to_owned()).collect(),
            in_the_way: Default::default(),
            left_out: Default::default(),
            kept: None,
        };
        let mut out = Vec::new();
        show(&status, &mut out).expect("written");
        String::from_utf8(out).expect("text")
    }

    /// Regression: a file saved since the last pass was listed below the words
    /// "no changes waiting", though it was nowhere but here.
    #[test]
    fn nothing_waits_only_when_every_file_was_sent() {
        assert!(told(&[]).contains("no changes waiting"));
        let text = told(&["plan.md"]);
        assert!(!text.contains("no changes waiting"), "{text}");
        assert!(text.contains("not sent yet:\n  plan.md\n"), "{text}");
    }
}
