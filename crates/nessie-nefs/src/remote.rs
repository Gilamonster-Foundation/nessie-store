//! The server, as the commands of [`nessie_tree::wire`] over `ssh`.

use crate::Error;
use content_addressable::ContentId;
use nessie_tree::wire::{
    Accepted, Id, MAX_LIST, Missing, Part, Parts, Reply, Root, Status, Stored, VERSION,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::process::{Command, Stdio};

/// The longest first line of an answer. `have` may name every id of a list.
const MAX_ANSWER: u64 = 4 * MAX_LIST;

/// How many ids go into one list: as many as surely fit.
const LIST: usize = 10_000;

/// Which volume, on which server, and under what name this copy works there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Remote {
    /// The program that connects, and its first arguments: `ssh`, and what it
    /// needs that is not in `~/.ssh/config`.
    pub ssh: Vec<String>,
    /// The host as `ssh` knows it, with the login if that is not in the
    /// configuration.
    pub host: String,
    /// The volume.
    pub volume: String,
    /// The name of this copy on the server. Copies of one login that share a
    /// name wait for each other's changes to land, and lose nothing.
    pub copy: String,
}

impl Remote {
    /// Refuse names that would not survive being words of a command.
    pub(crate) fn check(&self) -> Result<(), Error> {
        let word = |s: &str| {
            !s.is_empty()
                && s.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
        };
        for name in [&self.volume, &self.copy] {
            if !word(name) {
                return Err(Error::Invalid(format!("{name:?} is not a usable name")));
            }
        }
        if self.ssh.is_empty() || self.host.is_empty() || self.host.starts_with('-') {
            return Err(Error::Invalid(format!("{:?} is not a host", self.host)));
        }
        Ok(())
    }

    pub(crate) fn root(&self) -> Result<Root, Error> {
        self.ask(&format!("root {} trunk", self.volume), &[])
    }

    /// Hand each of `ids` to `take`, with its bytes. `take` checks them.
    pub(crate) fn get(
        &self,
        ids: &[Id],
        mut take: impl FnMut(&Id, u64, &mut dyn Read) -> Result<(), Error>,
    ) -> Result<(), Error> {
        for ids in ids.chunks(LIST) {
            let write = |to: &mut dyn Write| to.write_all(&list(ids));
            self.run(&format!("get {}", self.volume), write, |from| {
                if answer::<Parts>(from)?.parts != ids.len() {
                    return Err(Error::Answer("not as many parts as asked for".into()));
                }
                for id in ids {
                    let part: Part = line(from, 1024)?;
                    let size = part.size.filter(|_| part.id == *id);
                    let size =
                        size.ok_or_else(|| Error::Answer(format!("{id} is not on the server")))?;
                    let mut bytes = from.take(size);
                    take(id, size, &mut bytes)?;
                    if bytes.limit() > 0 {
                        return Err(Error::Unreachable("the answer stopped short".into()));
                    }
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    /// Which of `ids` the server lacks.
    pub(crate) fn have(&self, ids: &[Id]) -> Result<Vec<Id>, Error> {
        let mut missing = Vec::new();
        for ids in ids.chunks(LIST) {
            let answer: Missing = self.ask(&format!("have {}", self.volume), &list(ids))?;
            missing.extend(answer.missing);
        }
        Ok(missing)
    }

    /// Send `ids`. `open` gives the size and the bytes of each.
    pub(crate) fn put(
        &self,
        ids: &[Id],
        open: impl Fn(&Id) -> io::Result<(u64, Box<dyn Read + Send>)> + Sync,
    ) -> Result<(), Error> {
        let write = |to: &mut dyn Write| {
            for id in ids {
                let (size, mut bytes) = open(id)?;
                let part = Part {
                    id: *id,
                    size: Some(size),
                };
                serde_json::to_writer(&mut *to, &part)?;
                to.write_all(b"\n")?;
                io::copy(&mut bytes, to)?;
            }
            Ok(())
        };
        let command = format!("put {}", self.volume);
        let stored: Stored = self.run(&command, write, |from| answer(from))?;
        if stored.stored != ids.len() {
            return Err(Error::Answer("not everything that was sent".into()));
        }
        Ok(())
    }

    pub(crate) fn submit(&self, change: &ContentId) -> Result<Accepted, Error> {
        let command = format!("submit {} {} {change}", self.volume, self.copy);
        self.ask(&command, &[])
    }

    pub(crate) fn status(&self, changes: &[ContentId]) -> Result<Status, Error> {
        let ids: Vec<Id> = changes.iter().map(|id| (*id).into()).collect();
        let command = format!("status {} {}", self.volume, self.copy);
        self.ask(&command, &list(&ids))
    }

    fn ask<T: DeserializeOwned>(&self, command: &str, input: &[u8]) -> Result<T, Error> {
        self.run(command, |to| to.write_all(input), |from| answer(from))
    }

    /// Run one command of the contract: `write` its input while `read` takes
    /// its answer.
    fn run<T>(
        &self,
        command: &str,
        write: impl FnOnce(&mut dyn Write) -> io::Result<()> + Send,
        read: impl FnOnce(&mut dyn BufRead) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let mut child = Command::new(&self.ssh[0])
            .args(&self.ssh[1..])
            // Nobody is there to type a password, and a connection that died
            // must be noticed. There is no limit on how long a live one takes.
            .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=15"])
            .args([
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=3",
            ])
            .arg("--")
            .arg(&self.host)
            .arg(format!("nefs/{VERSION} {command}"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| Error::Unreachable(format!("{}: {e}", self.ssh[0])))?;
        let stdin = child.stdin.take().expect("a pipe");
        let stdout = child.stdout.take().expect("a pipe");
        let mut stderr = child.stderr.take().expect("a pipe");
        let (read, wrote, said) = std::thread::scope(|scope| {
            let writing = scope.spawn(move || {
                let mut to = BufWriter::with_capacity(64 * 1024, stdin);
                write(&mut to).and_then(|()| to.flush())
            });
            let listening = scope.spawn(move || {
                let mut said = Vec::new();
                // Only for the message. What cannot be read is not in it.
                let _ = stderr.read_to_end(&mut said);
                String::from_utf8_lossy(&said).trim().to_owned()
            });
            let mut from = BufReader::with_capacity(64 * 1024, stdout);
            let read = read(&mut from);
            // Ends a program that still writes, and so the thread that feeds it.
            drop(from);
            if read.is_err() {
                // It fails only if the program is gone already.
                let _ = child.kill();
            }
            (read, writing.join(), listening.join())
        });
        child.wait()?;
        let said = said.unwrap_or_default();
        match read {
            // What the program said is a better reason than that it stopped.
            Err(Error::Unreachable(_)) if !said.is_empty() => Err(Error::Unreachable(said)),
            // A content that could not be read here is the reason for a
            // command that came to nothing. A server that hangs up early has
            // said why, which is in `read`.
            Err(Error::Unreachable(why)) => match wrote {
                Ok(Err(e)) if e.kind() != io::ErrorKind::BrokenPipe => Err(e.into()),
                _ => Err(Error::Unreachable(why)),
            },
            read => read,
        }
    }
}

fn list(ids: &[Id]) -> Vec<u8> {
    let lines: String = ids.iter().map(|id| format!("{id}\n")).collect();
    lines.into_bytes()
}

fn line<T: DeserializeOwned>(from: &mut dyn BufRead, limit: u64) -> Result<T, Error> {
    let mut line = Vec::new();
    from.take(limit)
        .read_until(b'\n', &mut line)
        .map_err(|e| Error::Unreachable(e.to_string()))?;
    if line.is_empty() {
        return Err(Error::Unreachable("the server hung up".into()));
    }
    serde_json::from_slice(&line).map_err(|e| Error::Answer(e.to_string()))
}

fn answer<T: DeserializeOwned>(from: &mut dyn BufRead) -> Result<T, Error> {
    let reply: Reply<T> = line(from, MAX_ANSWER)?;
    match (reply.ok, reply.error) {
        (Some(ok), _) if reply.nefs == VERSION => Ok(ok),
        (_, Some(refusal)) => Err(Error::Refused(refusal)),
        _ => Err(Error::Answer(format!("version {}", reply.nefs))),
    }
}
