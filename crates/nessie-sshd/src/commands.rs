//! The commands a client that keeps its own copy of a volume sends. The
//! contract is in [`nessie_tree::wire`].

use crate::mounts::{Mounts, Served};
use nessie_tree::digest;
use nessie_tree::wire::{self, Code, Part, Parts, Refusal, Reply, Root};
use russh::Channel;
use russh::server::Msg;
use serde::Serialize;
use std::io::Read as _;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, BufWriter};
use tokio::sync::mpsc;
use tokio::task::spawn_blocking;
use tracing::{error, info, warn};

/// What every command of the contract starts with.
pub(crate) const PREFIX: &str = "nefs/";

/// Why a command ended early.
enum Failure {
    /// The client is told.
    Refused(Refusal),
    /// Nobody is left to tell, or part of an answer is already out. The client
    /// sees an answer that stops short.
    Broken(String),
}

impl From<std::io::Error> for Failure {
    fn from(e: std::io::Error) -> Self {
        Self::Broken(e.to_string())
    }
}

type Done<T> = Result<T, Failure>;

fn refuse(code: Code, message: impl Into<String>) -> Failure {
    Failure::Refused(Refusal {
        code,
        message: message.into(),
    })
}

/// The server failed. The log has the details, and the client gets none: they
/// may name paths of the server.
fn failed(what: &str, e: impl std::fmt::Display) -> Failure {
    error!(error = %e, "{what} failed");
    refuse(Code::Server, format!("{what} failed"))
}

/// Serve one command on its channel, then close the channel.
pub(crate) async fn run(
    line: String,
    login: String,
    mounts: Arc<Mounts>,
    channel: Channel<Msg>,
    // Shutdown waits until this is dropped.
    _alive: mpsc::Sender<()>,
) {
    let (mut input, output) = channel.split();
    let status = {
        let mut writer = BufWriter::with_capacity(64 * 1024, output.make_writer());
        let mut reader = input.make_reader();
        let served = match serve(&line, &login, &mounts, &mut reader, &mut writer).await {
            Err(Failure::Refused(refusal)) => {
                info!(login, "refused a command: {}", refusal.message);
                let reply = Reply::<()> {
                    nefs: wire::VERSION,
                    ok: None,
                    error: Some(refusal),
                };
                json(&mut writer, &reply).await.and(Ok(1))
            }
            Err(broken) => Err(broken),
            Ok(()) => Ok(0),
        };
        match (served, writer.flush().await) {
            (Ok(status), Ok(())) => status,
            (Err(Failure::Broken(why)), _) => {
                warn!(login, "a command broke off: {why}");
                1
            }
            _ => 1,
        }
    };
    // Each fails only when the client is gone.
    let _ = output.exit_status(status).await;
    let _ = output.eof().await;
    let _ = output.close().await;
}

async fn serve(
    line: &str,
    login: &str,
    mounts: &Mounts,
    input: &mut (impl AsyncRead + Unpin),
    out: &mut (impl AsyncWrite + Unpin),
) -> Done<()> {
    let words: Vec<&str> = line.split_ascii_whitespace().collect();
    let version = words.first().and_then(|word| word.strip_prefix(PREFIX));
    if version != Some(&wire::VERSION.to_string()) {
        return Err(refuse(
            Code::Version,
            format!("this server speaks {PREFIX}{} only", wire::VERSION),
        ));
    }
    match words[1..] {
        ["root", volume, "trunk"] => root(look(mounts, volume, login)?, out).await,
        ["get", volume] => get(look(mounts, volume, login)?, input, out).await,
        _ => Err(refuse(Code::Request, "not a command of this version")),
    }
}

/// The volume, if `login` may look at it. A volume that does not exist and one
/// the login has no role on get the same answer.
fn look(mounts: &Mounts, volume: &str, login: &str) -> Done<Served> {
    mounts
        .role(volume, login)
        .and_then(|_| mounts.served(volume))
        .ok_or_else(|| refuse(Code::Volume, "no such volume"))
}

async fn json(out: &mut (impl AsyncWrite + Unpin), value: &impl Serialize) -> Done<()> {
    let mut line = serde_json::to_vec(value).map_err(|e| Failure::Broken(e.to_string()))?;
    line.push(b'\n');
    Ok(out.write_all(&line).await?)
}

async fn answer(out: &mut (impl AsyncWrite + Unpin), ok: impl Serialize) -> Done<()> {
    let reply = Reply {
        nefs: wire::VERSION,
        ok: Some(ok),
        error: None,
    };
    json(out, &reply).await
}

async fn root(volume: Served, out: &mut (impl AsyncWrite + Unpin)) -> Done<()> {
    // The first time, this builds the tree of the whole volume.
    let published = spawn_blocking(move || volume.trees.publish(&*volume.repo))
        .await
        .map_err(|e| failed("publishing the tree", e))?
        .map_err(|e| failed("publishing the tree", e))?;
    answer(out, Root::new(&published.commit, published.root)).await
}

async fn get(
    volume: Served,
    input: &mut (impl AsyncRead + Unpin),
    out: &mut (impl AsyncWrite + Unpin),
) -> Done<()> {
    let ids = list(input).await?;
    answer(out, Parts { parts: ids.len() }).await?;
    for (id, hash) in ids {
        let trees = volume.trees.clone();
        let content = spawn_blocking(move || {
            let (blobs, digest) = (trees.blobs(), digest(hash));
            if !blobs.has(&digest)? {
                return Ok(None);
            }
            let mut content = Vec::new();
            blobs.get(&digest)?.read_to_end(&mut content)?;
            Ok::<_, Box<dyn std::error::Error + Send + Sync>>(Some(content))
        })
        .await
        .map_err(|e| Failure::Broken(format!("reading {id} panicked: {e}")))?
        .map_err(|e| Failure::Broken(format!("reading {id}: {e}")))?;
        let size = content.as_ref().map(|content| content.len() as u64);
        json(out, &Part { id, size }).await?;
        out.write_all(&content.unwrap_or_default()).await?;
    }
    Ok(())
}

/// The ids on the command's input, to its end, each with the hash in it.
///
/// All of it is read before anything is answered. A client that writes its
/// whole list and only then reads would otherwise wait on a server that waits
/// for it to read.
async fn list(input: &mut (impl AsyncRead + Unpin)) -> Done<Vec<(wire::Id, [u8; 32])>> {
    let mut text = String::new();
    let mut limited = input.take(wire::MAX_LIST + 1);
    let read = limited.read_to_string(&mut text).await;
    if read.map_err(|_| refuse(Code::Request, "not a list of ids"))? as u64 > wire::MAX_LIST {
        return Err(refuse(Code::Request, "the list of ids is too long"));
    }
    text.split_ascii_whitespace()
        .map(|word| {
            let id: wire::Id = word
                .parse()
                .map_err(|_| refuse(Code::Request, "not a list of ids"))?;
            let hash = wire::hash(&id).ok_or_else(|| {
                refuse(Code::Request, format!("{id} is not an id a tree can hold"))
            })?;
            Ok((id, hash))
        })
        .collect()
}
