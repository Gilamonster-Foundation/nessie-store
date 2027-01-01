//! The commands a client that keeps its own copy of a volume sends. The
//! contract is in [`nessie_tree::wire`].

use crate::Role;
use crate::mounts::{self, Mounts, Served};
use bytes::{Buf as _, Bytes};
use content_addressable::ContentId;
use nessie_backend_core::BackendError;
use nessie_repo::{RepoError, WorkspaceId};
use nessie_tree::wire::{
    self, Accepted, Code, Landed, Missing, Part, Parts, Refusal, Reply, Root, Status, Stored,
};
use nessie_tree::{Error as TreeError, Refused, digest};
use russh::Channel;
use russh::server::Msg;
use serde::Serialize;
use std::io::{self, Read};
use std::sync::Arc;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite,
    AsyncWriteExt as _, BufReader, BufWriter,
};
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
        let mut reader = BufReader::with_capacity(64 * 1024, input.make_reader());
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
    input: &mut (impl AsyncBufRead + Unpin),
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
        ["have", volume] => have(change(mounts, volume, login)?, input, out).await,
        ["put", volume] => put(change(mounts, volume, login)?, input, out).await,
        ["submit", volume, workspace, id] => {
            let id = id
                .parse()
                .map_err(|_| refuse(Code::Request, "not the id of a change"))?;
            let served = change(mounts, volume, login)?;
            submit(served, copy_of(login, workspace)?, id, out).await
        }
        ["status", volume, workspace] => {
            let served = look(mounts, volume, login)?;
            status(served, copy_of(login, workspace)?, input, out).await
        }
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

/// The volume, if `login` may change it.
fn change(mounts: &Mounts, volume: &str, login: &str) -> Done<Served> {
    let served = look(mounts, volume, login)?;
    if mounts.role(volume, login) < Some(Role::Write) {
        return Err(refuse(Code::Role, "the volume is read-only for this login"));
    }
    Ok(served)
}

/// The workspace of a client's own copy.
fn copy_of(login: &str, workspace: &str) -> Done<WorkspaceId> {
    // That one belongs to the login's mount, which writes to it as it likes.
    if workspace == mounts::WORKSPACE {
        return Err(refuse(
            Code::Request,
            format!("{workspace} is the workspace over SFTP: name the copy something else"),
        ));
    }
    WorkspaceId::new(login, workspace).map_err(|e| refuse(Code::Request, e.to_string()))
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
    let published = blocking("publishing the tree", move || {
        volume.trees.publish(&*volume.repo)
    })
    .await?;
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

/// Run `work` on a blocking thread. `what` names it in the log and the answer.
async fn blocking<T: Send + 'static>(
    what: &str,
    work: impl FnOnce() -> Result<T, TreeError> + Send + 'static,
) -> Done<T> {
    let refused = match spawn_blocking(work).await {
        Err(panicked) => return Err(failed(what, panicked)),
        Ok(Ok(done)) => return Ok(done),
        Ok(Err(refused)) => refused,
    };
    let code = match &refused {
        TreeError::Refused(Refused::Missing(_)) => Code::Missing,
        TreeError::Refused(Refused::Base(_)) => Code::Base,
        TreeError::Refused(Refused::Previous(_)) => Code::Previous,
        TreeError::Repo(RepoError::Busy(_)) => Code::Busy,
        TreeError::Node(content_addressable::store::StoreError::NotFound(_)) => Code::Missing,
        TreeError::Refused(_)
        | TreeError::TooLarge
        | TreeError::NotADirectory(_)
        | TreeError::Node(content_addressable::store::StoreError::Content(_))
        | TreeError::Repo(RepoError::InvalidPath(_)) => Code::Request,
        _ => return Err(failed(what, refused)),
    };
    Err(refuse(code, refused.to_string()))
}

async fn have(
    volume: Served,
    input: &mut (impl AsyncRead + Unpin),
    out: &mut (impl AsyncWrite + Unpin),
) -> Done<()> {
    let ids = list(input).await?;
    let missing = blocking("looking for contents", move || {
        let mut missing = Vec::new();
        for (id, hash) in ids {
            if !volume.trees.blobs().has(&digest(hash))? {
                missing.push(id);
            }
        }
        Ok(missing)
    });
    answer(
        out,
        Missing {
            missing: missing.await?,
        },
    )
    .await
}

/// The longest line before the bytes of a part.
const MAX_LINE: u64 = 1024;

async fn put(
    volume: Served,
    input: &mut (impl AsyncBufRead + Unpin),
    out: &mut (impl AsyncWrite + Unpin),
) -> Done<()> {
    let mut stored = 0;
    loop {
        let mut line = Vec::new();
        (&mut *input)
            .take(MAX_LINE)
            .read_until(b'\n', &mut line)
            .await?;
        if line.is_empty() {
            return answer(out, Stored { stored }).await;
        }
        let part: Option<Part> = serde_json::from_slice(&line).ok();
        let Some((id, Some(hash), mut left)) =
            part.and_then(|part| Some((part.id, wire::hash(&part.id), part.size?)))
        else {
            return Err(refuse(Code::Request, "not a part of a tree"));
        };

        // The store writes on a blocking thread, and takes what arrives here.
        let (pieces, arrived) = mpsc::channel(4);
        let trees = volume.trees.clone();
        let writing = spawn_blocking(move || {
            let mut pieces = Pieces {
                arrived,
                now: Bytes::new(),
            };
            trees.blobs().put_keyed(&digest(hash), &mut pieces)
        });
        while left > 0 {
            let mut piece = bytes::BytesMut::with_capacity(64 * 1024);
            let read = (&mut *input).take(left).read_buf(&mut piece).await?;
            left -= read as u64;
            // The store gave up, and says why below.
            if read == 0 || pieces.send(piece.freeze()).await.is_err() {
                break;
            }
        }
        // The end of the content, as far as the store sees. One that was cut
        // short does not match its id, so it is not stored.
        drop(pieces);
        match writing.await.map_err(|e| failed("storing a content", e))? {
            Ok(()) => stored += 1,
            Err(BackendError::InvalidArgument(_)) => {
                let why = format!("what was sent as {id} is something else");
                return Err(refuse(Code::Request, why));
            }
            Err(e) => return Err(failed("storing a content", e)),
        }
    }
}

/// The pieces of one content as they arrive, for a reader that blocks.
struct Pieces {
    arrived: mpsc::Receiver<Bytes>,
    now: Bytes,
}

impl Read for Pieces {
    fn read(&mut self, to: &mut [u8]) -> io::Result<usize> {
        while self.now.is_empty() {
            match self.arrived.blocking_recv() {
                Some(piece) => self.now = piece,
                None => return Ok(0),
            }
        }
        let n = to.len().min(self.now.len());
        self.now.copy_to_slice(&mut to[..n]);
        Ok(n)
    }
}

async fn submit(
    volume: Served,
    workspace: WorkspaceId,
    id: ContentId,
    out: &mut (impl AsyncWrite + Unpin),
) -> Done<()> {
    let landed = blocking("taking a change", move || {
        let landed = volume.trees.submit(&*volume.repo, &workspace, &id)?;
        if landed.is_none() {
            info!(%workspace, change = %id, "took a change");
            (volume.finished)(&workspace);
        }
        Ok(landed.map(|commit| commit.to_string()))
    });
    answer(
        out,
        Accepted {
            landed: landed.await?,
        },
    )
    .await
}

async fn status(
    volume: Served,
    workspace: WorkspaceId,
    input: &mut (impl AsyncRead + Unpin),
    out: &mut (impl AsyncWrite + Unpin),
) -> Done<()> {
    let ids = list(input).await?;
    let status = blocking("reading the history", move || {
        let repo = &*volume.repo;
        // Read before the history: a change that lands in between is then
        // reported as both, and never as neither.
        let pending = repo
            .workspaces()?
            .iter()
            .any(|found| found.id == workspace && found.pending.is_some());
        let mut landed = Vec::new();
        for id in ids.iter().filter_map(|(id, _)| id.as_content()) {
            if let Some(commit) = volume.trees.landed(repo, workspace.login(), id)? {
                landed.push(Landed {
                    change: *id,
                    commit: commit.to_string(),
                });
            }
        }
        Ok(Status {
            commit: repo.trunk()?.to_string(),
            pending,
            landed,
        })
    });
    answer(out, status.await?).await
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
