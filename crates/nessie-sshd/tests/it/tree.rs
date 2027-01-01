//! The commands of a client with its own copy, sent with the stock `ssh`.

use crate::harness::{
    Fixture, HANG_GUARD, Running, config, keys_for, land, login_as, volume, workspace,
};
use content_addressable::store::{MemoryStore, NodeStore as _, NodeStoreExt as _};
use content_addressable::structures::dir_tree::{DirNode, Link, snapshot};
use content_addressable::{ClassifiedCid, ContentId, RawContentId};
use nessie_repo::{Edit, LandOutcome, Repo, WorkspaceId};
use nessie_repo_mem::MemRepo;
use nessie_sshd::Role;
use nessie_tree::wire::{
    Accepted, Code, Landed, Missing, Part, Parts, Reply, Root, Status, Stored,
};
use nessie_tree::{Change, apply};
use russh::keys::PrivateKey;
use russh::keys::ssh_key::LineEnding;
use serde::de::DeserializeOwned;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Cursor;
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::AsyncWriteExt as _;
use tokio::process::Command;
use tokio::sync::mpsc::unbounded_channel;

/// Run `ssh HOST command` with `input`, which is written whole before anything
/// is read. Returns what it printed and its exit status.
async fn ssh(
    addr: std::net::SocketAddr,
    login: &str,
    key: &PrivateKey,
    command: &str,
    input: Vec<u8>,
) -> (Vec<u8>, i32) {
    let dir = tempfile::tempdir().expect("a directory");
    let identity = dir.path().join("id");
    key.write_openssh_file(&identity, LineEnding::LF)
        .expect("the key file");
    let mut child = Command::new("ssh")
        .args(["-F", "/dev/null", "-p", &addr.port().to_string(), "-i"])
        .arg(&identity)
        .args(["-o", "StrictHostKeyChecking=no", "-o", "LogLevel=ERROR"])
        .args(["-o", "UserKnownHostsFile=/dev/null", "-o", "BatchMode=yes"])
        .args(["-o", "IdentitiesOnly=yes", "-o", "IdentityAgent=none"])
        .arg(format!("{login}@127.0.0.1"))
        .arg(command)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("ssh runs");
    let mut stdin = child.stdin.take().expect("a pipe");
    let done = tokio::time::timeout(HANG_GUARD, async {
        // A refused command may be gone before it has read its input.
        let _ = stdin.write_all(&input).await;
        drop(stdin);
        child.wait_with_output().await.expect("ssh finishes")
    });
    let output = done.await.expect("the command finishes");
    (output.stdout, output.status.code().expect("an exit status"))
}

fn line<T: DeserializeOwned>(out: &mut &[u8]) -> T {
    let end = out.iter().position(|b| *b == b'\n').expect("a line");
    let value = serde_json::from_slice(&out[..end]).expect("JSON");
    *out = &out[end + 1..];
    value
}

fn refusal(out: &[u8]) -> Code {
    let mut rest = out;
    let reply: Reply<serde_json::Value> = line(&mut rest);
    assert!(reply.ok.is_none() && rest.is_empty(), "{reply:?}");
    reply.error.expect("a refusal").code
}

fn write(path: &str, contents: &[u8]) -> Edit {
    Edit::Write {
        path: path.parse().expect("a path"),
        contents: Box::new(Cursor::new(contents.to_vec())),
        executable: false,
    }
}

fn put(repo: &MemRepo, login: &str, edits: Vec<Edit>) {
    let id = workspace(login);
    repo.open_workspace(&id).expect("open");
    repo.apply(&id, edits).expect("apply");
    repo.finish(&id, "change").expect("finish");
    land(repo, login);
}

/// Ask for `ids` and check each part against its id.
async fn fetch(fx: &Fixture, login: &str, ids: &[ClassifiedCid]) -> Vec<Option<Vec<u8>>> {
    let list: String = ids.iter().map(|id| format!("{id}\n")).collect();
    let (out, status) = ssh(
        fx.server.addr,
        login,
        &fx.keys[login],
        "nefs/1 get vol",
        list.into_bytes(),
    )
    .await;
    assert_eq!(status, 0);
    let mut out = &out[..];
    let reply: Reply<Parts> = line(&mut out);
    assert_eq!(reply.ok.expect("an answer").parts, ids.len());
    let mut contents = Vec::new();
    for id in ids {
        let part: Part = line(&mut out);
        assert_eq!(part.id, *id, "in the order asked for");
        contents.push(part.size.map(|size| {
            let (content, rest) = out.split_at(usize::try_from(size).expect("a size"));
            out = rest;
            let good = match id.as_raw() {
                Some(raw) => raw.verify(content),
                None => {
                    ContentId::from_canonical_bytes_checked(content)
                        .ok()
                        .as_ref()
                        == id.as_content()
                }
            };
            assert!(good, "{id} names other bytes");
            content.to_vec()
        }));
    }
    assert!(out.is_empty(), "nothing follows the last part");
    contents
}

/// Conformance case 1: the tree of a volume and every content in it, each
/// checked, starting from nothing but the volume's name.
#[tokio::test]
async fn a_client_fetches_the_whole_trunk_and_checks_every_part() {
    let fx = Fixture::start(&["alice"]).await;
    let files: BTreeMap<String, Vec<u8>> = [
        ("plan.md", b"the plan".to_vec()),
        ("docs/a/deep.txt", b"deep".to_vec()),
        (
            "docs/big.bin",
            (0..3_000_000_u32).map(|i| (i % 251) as u8).collect(),
        ),
        ("empty", Vec::new()),
    ]
    .map(|(path, contents)| (path.to_owned(), contents))
    .into();
    put(
        &fx.repo,
        "alice",
        files.iter().map(|(path, data)| write(path, data)).collect(),
    );

    let (out, status) = ssh(
        fx.server.addr,
        "alice",
        &fx.keys["alice"],
        "nefs/1 root vol trunk",
        Vec::new(),
    )
    .await;
    assert_eq!(status, 0);
    let reply: Reply<Root> = line(&mut &out[..]);
    let root = reply.ok.expect("an answer");
    assert_eq!(root.commit, fx.repo.trunk().expect("trunk").to_string());

    let mut found = BTreeMap::new();
    // Every link still to follow, by path. The root is itself a link.
    let top = fetch(&fx, "alice", &[root.root.into()]).await;
    let top: Link = node(top[0].as_ref());
    let mut todo = vec![(String::new(), top)];
    while !todo.is_empty() {
        let ids: Vec<ClassifiedCid> = todo
            .iter()
            .map(|(_, link)| match link {
                Link::Dir { id } => (*id).into(),
                Link::File { id, .. } => (*id).into(),
                other => panic!("the volume holds no {other:?}"),
            })
            .collect();
        let contents = fetch(&fx, "alice", &ids).await;
        let mut next = Vec::new();
        for ((path, link), content) in todo.into_iter().zip(contents) {
            if let Link::File { size, .. } = link {
                let content = content.expect("the server has it");
                assert_eq!(content.len() as u64, size);
                found.insert(path, content);
                continue;
            }
            let dir: DirNode = node(content.as_ref());
            for (name, link) in dir.entries() {
                let path = if path.is_empty() {
                    name.clone()
                } else {
                    format!("{path}/{name}")
                };
                next.push((path, link.clone()));
            }
        }
        todo = next;
    }
    assert_eq!(found, files);
    fx.server.stop().await;
}

fn node<T: serde::Serialize + DeserializeOwned>(bytes: Option<&Vec<u8>>) -> T {
    content_addressable::canonical::from_canonical_dagcbor_checked(
        bytes.expect("the server has it"),
    )
    .expect("a node")
}

/// The server answers a list only once it has read all of it. Otherwise this
/// client, which writes first and reads later, would wait forever.
#[tokio::test]
async fn a_list_of_any_allowed_length_is_answered_in_full() {
    let fx = Fixture::start(&["alice"]).await;
    let (here, missing) = (vec![7_u8; 2000], RawContentId::from_content(b"not there"));
    put(&fx.repo, "alice", vec![write("a", &here)]);
    let alice = &fx.keys["alice"];
    let (_, status) = ssh(
        fx.server.addr,
        "alice",
        alice,
        "nefs/1 root vol trunk",
        Vec::new(),
    )
    .await;
    assert_eq!(status, 0);

    let id = RawContentId::from_content(&here);
    let mut ids: Vec<ClassifiedCid> = vec![id.into(); 17_000];
    ids[3] = missing.into();
    let got = fetch(&fx, "alice", &ids).await;
    assert_eq!(
        got.iter().filter(|c| c.as_ref() == Some(&here)).count(),
        16_999
    );
    assert_eq!(got[3], None);

    let long = format!("{id}\n").repeat(18_000).into_bytes();
    let (out, status) = ssh(fx.server.addr, "alice", alice, "nefs/1 get vol", long).await;
    assert_eq!((refusal(&out), status), (Code::Request, 1));
    fx.server.stop().await;
}

#[tokio::test]
async fn a_request_is_refused_with_a_reason_and_hides_other_volumes() {
    let dir = tempfile::tempdir().expect("a directory");
    let (source, keys) = keys_for(&["alice", "bob"]);
    let (sender, _finished) = unbounded_channel();
    let repo = Arc::new(MemRepo::new());
    let server = Running::start(
        config(dir.path(), &["alice", "bob"]),
        vec![volume("vol", &repo, &[("alice", Role::Read)], &sender)],
        source,
    )
    .await;
    let ask = async |login: &str, command: &str, input: &[u8]| {
        ssh(server.addr, login, &keys[login], command, input.to_vec()).await
    };

    let (out, status) = ask("alice", "nefs/1 root vol trunk", b"").await;
    assert_eq!(status, 0, "a reader may read");
    let reply: Reply<Root> = line(&mut &out[..]);
    assert!(reply.ok.is_some());

    let hidden = ask("bob", "nefs/1 root vol trunk", b"").await;
    assert_eq!(hidden, ask("bob", "nefs/1 root nowhere trunk", b"").await);
    assert_eq!((refusal(&hidden.0), hidden.1), (Code::Volume, 1));
    let (out, _) = ask("bob", "nefs/1 get vol", b"").await;
    assert_eq!(refusal(&out), Code::Volume);

    for (command, input, code) in [
        ("nefs/2 root vol trunk", &b""[..], Code::Version),
        ("nefs/0 root vol trunk", b"", Code::Version),
        ("nefs/ root vol trunk", b"", Code::Version),
        ("nefs/1", b"", Code::Request),
        ("nefs/1 root vol", b"", Code::Request),
        ("nefs/1 root vol main", b"", Code::Request),
        ("nefs/1 drop vol", b"", Code::Request),
        ("nefs/1 get vol", b"../../etc/passwd\n", Code::Request),
        ("nefs/1 get vol", b"\xff\xfe\n", Code::Request),
        // A git commit named as IPLD does: an id, but not one of a tree.
        (
            "nefs/1 get vol",
            b"baf4bcfg3mbz3yj3njqyr3ifdaqyfv3prei6h6bq\n",
            Code::Request,
        ),
    ] {
        let (out, status) = ask("alice", command, input).await;
        assert_eq!((refusal(&out), status), (code, 1), "{command}");
    }

    // The connection of a refused command is still good, and any command that
    // is not of the contract is refused as before.
    let ssh = login_as(server.addr, "alice", &keys["alice"]).await;
    let mut channel = ssh
        .expect("the login is accepted")
        .channel_open_session()
        .await
        .expect("a channel");
    channel.exec(true, "nef").await.expect("the request");
    assert!(matches!(
        channel.wait().await,
        Some(russh::ChannelMsg::Failure)
    ));
    server.stop().await;
}

/// A client's own copy of the volume `vol`, as far as a test needs one.
struct Copy<'a> {
    fx: &'a Fixture,
    login: &'a str,
    nodes: MemoryStore,
    contents: Vec<Vec<u8>>,
    /// The tree the next change is made to.
    tree: ContentId,
    base: String,
    previous: Option<ContentId>,
}

impl<'a> Copy<'a> {
    /// A copy of a volume that holds exactly `files`.
    async fn of(fx: &'a Fixture, login: &'a str, files: &[(&str, &[u8])]) -> Self {
        let dir = tempfile::tempdir().expect("a directory");
        for (path, contents) in files {
            std::fs::write(dir.path().join(path), contents).expect("write");
        }
        let mut nodes = MemoryStore::new();
        let top = snapshot(&mut nodes, dir.path()).expect("snapshot");
        let tree = nodes.put_node(&top).expect("put");
        let root: Root = ok(run(fx, login, "nefs/1 root vol trunk", Vec::new()).await);
        assert_eq!(root.root, tree, "the server holds the same files");
        Self {
            fx,
            login,
            nodes,
            contents: Vec::new(),
            tree,
            base: root.commit,
            previous: None,
        }
    }

    /// Make a change: each path gets a content, or goes.
    fn change(&mut self, files: &[(&str, Option<&[u8]>)]) -> ContentId {
        let mut links = Vec::new();
        for (path, contents) in files {
            let link = contents.map(|contents| {
                self.contents.push(contents.to_vec());
                Link::File {
                    id: RawContentId::from_content(contents),
                    size: contents.len() as u64,
                    also: BTreeSet::new(),
                    exec: false,
                }
            });
            links.push((path.parse().expect("a path"), link));
        }
        self.tree = apply(&mut self.nodes, Some(&self.tree), &links).expect("apply");
        let change = Change {
            nefs: 1,
            base: self.base.clone(),
            previous: self.previous,
            tree: self.tree,
            made: 1_798_761_600,
        };
        let id = self.nodes.put_node(&change).expect("put");
        self.previous = Some(id);
        id
    }

    /// Every id of the copy: its changes, its nodes and its new contents.
    fn ids(&self) -> Vec<ClassifiedCid> {
        let contents = self
            .contents
            .iter()
            .map(|c| RawContentId::from_content(c).into());
        let mut ids: Vec<ClassifiedCid> = contents.collect();
        let mut todo = vec![self.tree];
        let mut change = self.previous;
        while let Some(id) = change {
            let made: Change = self.nodes.get_node(&id).expect("a change");
            todo.extend([id, made.tree]);
            change = made.previous;
        }
        while let Some(id) = todo.pop() {
            ids.push(id.into());
            if let Ok(Link::Dir { id }) = self.nodes.get_node::<Link>(&id) {
                todo.push(id);
            } else if let Ok(dir) = self.nodes.get_node::<DirNode>(&id) {
                todo.extend(dir.entries().values().filter_map(|link| match link {
                    Link::Dir { id } => Some(*id),
                    _ => None,
                }));
            }
        }
        ids.sort_by_key(ToString::to_string);
        ids.dedup();
        ids
    }

    async fn missing(&self) -> Vec<ClassifiedCid> {
        let list: String = self.ids().iter().map(|id| format!("{id}\n")).collect();
        let answer = run(self.fx, self.login, "nefs/1 have vol", list.into_bytes()).await;
        ok::<Missing>(answer).missing
    }

    /// `ids` as `put` takes them.
    fn parts(&self, ids: &[ClassifiedCid]) -> Vec<u8> {
        let mut parts = Vec::new();
        for id in ids {
            let bytes = match id.as_content() {
                Some(node) => self.nodes.get_unverified(node).expect("a node"),
                None => {
                    let named = |c: &&Vec<u8>| Some(&RawContentId::from_content(c)) == id.as_raw();
                    self.contents.iter().find(named).expect("a content").clone()
                }
            };
            parts.extend(part(id, &bytes));
        }
        parts
    }

    async fn send(&self) {
        let missing = self.missing().await;
        let parts = self.parts(&missing);
        let stored: Stored = ok(run(self.fx, self.login, "nefs/1 put vol", parts).await);
        assert_eq!(stored.stored, missing.len());
        assert_eq!(self.missing().await, []);
    }

    async fn submit(&self, id: &ContentId) -> (Vec<u8>, i32) {
        let command = format!("nefs/1 submit vol laptop {id}");
        run(self.fx, self.login, &command, Vec::new()).await
    }

    async fn status(&self, id: &ContentId) -> Status {
        let list = format!("{id}\n").into_bytes();
        ok(run(self.fx, self.login, "nefs/1 status vol laptop", list).await)
    }

    /// What the merge loop does for the copy's workspace.
    fn land(&self) -> String {
        let id = WorkspaceId::new(self.login, "laptop").expect("an id");
        let repo = &self.fx.repo;
        repo.rebase(&id).expect("a rebase");
        match repo.land(&id, &repo.trunk().expect("trunk")) {
            Ok(LandOutcome::Landed { trunk }) => trunk.to_string(),
            other => panic!("expected a landing, got {other:?}"),
        }
    }
}

async fn run(fx: &Fixture, login: &str, command: &str, input: Vec<u8>) -> (Vec<u8>, i32) {
    ssh(fx.server.addr, login, &fx.keys[login], command, input).await
}

fn ok<T: DeserializeOwned>((out, status): (Vec<u8>, i32)) -> T {
    let reply: Reply<T> = line(&mut &out[..]);
    assert_eq!((reply.nefs, status), (1, 0), "{:?}", reply.error);
    reply.ok.expect("an answer")
}

fn part(id: &ClassifiedCid, bytes: &[u8]) -> Vec<u8> {
    let size = Some(bytes.len() as u64);
    let mut part = serde_json::to_vec(&Part { id: *id, size }).expect("JSON");
    part.push(b'\n');
    part.extend_from_slice(bytes);
    part
}

/// Conformance cases 2 and 3: a change lands under the identity of the key and
/// shows in a mount of the same volume, and the same change lands once.
#[tokio::test]
async fn a_change_made_on_a_copy_lands_once_and_shows_in_a_mount() {
    let fx = Fixture::start(&["alice", "bob"]).await;
    let files: [(&str, &[u8]); 2] = [("plan.md", b"the plan"), ("old.txt", b"old")];
    put(
        &fx.repo,
        "bob",
        files.map(|(path, data)| write(path, data)).into(),
    );
    let bob = fx.sftp("bob").await;
    let mut copy = Copy::of(&fx, "alice", &files).await;

    let big: Vec<u8> = (0..3_000_000_u32).map(|i| (i % 253) as u8).collect();
    let change = copy.change(&[
        ("plan.md", Some(b"a better plan")),
        ("docs/big.bin", Some(&big)),
        ("old.txt", None),
    ]);
    assert!(copy.missing().await.contains(&change.into()));
    copy.send().await;
    let taken: Accepted = ok(copy.submit(&change).await);
    assert_eq!(taken.landed, None, "taken, and waiting for the merge loop");
    let status = copy.status(&change).await;
    assert!(status.pending && status.landed.is_empty());
    assert_eq!(refusal(&copy.submit(&change).await.0), Code::Busy);

    let commit = copy.land();
    let landed = vec![Landed {
        change,
        commit: commit.clone(),
    }];
    let status = copy.status(&change).await;
    assert!(!status.pending);
    assert_eq!((&status.landed, &status.commit), (&landed, &commit));
    let log = fx.repo.trunk_log(1).expect("log");
    assert_eq!(log[0].author, "alice");
    assert_eq!(
        log[0].description,
        format!(
            "3 file(s) changed\n\nold.txt\ndocs/big.bin\nplan.md\n\n\
             Nefs-Change: {change}\nNefs-Made: 2027-01-01T00:00:00Z"
        )
    );

    // Sent again, because the answer was lost: nothing new lands.
    let again: Accepted = ok(copy.submit(&change).await);
    assert_eq!(again.landed, Some(commit.clone()));
    assert_eq!(fx.repo.trunk().expect("trunk").to_string(), commit);

    fx.repo.rebase(&workspace("bob")).expect("rebase");
    assert_eq!(
        bob.read("/vol/plan.md").await.expect("read"),
        b"a better plan"
    );
    assert_eq!(bob.read("/vol/docs/big.bin").await.expect("read"), big);
    assert!(bob.read("/vol/old.txt").await.is_err());

    // The tree the client made is the tree the server publishes.
    let root: Root = ok(run(&fx, "alice", "nefs/1 root vol trunk", Vec::new()).await);
    assert_eq!(root.root, copy.tree);
    fx.server.stop().await;
}

/// Changes queue up on a copy that is offline. The second is made on top of
/// the first, and somebody else's work in between is not overwritten.
#[tokio::test]
async fn changes_made_one_on_another_land_in_order() {
    let fx = Fixture::start(&["alice", "bob"]).await;
    let files: [(&str, &[u8]); 1] = [("plan.md", b"zero")];
    put(&fx.repo, "bob", vec![write("plan.md", b"zero")]);
    let mut copy = Copy::of(&fx, "alice", &files).await;
    let first = copy.change(&[("plan.md", Some(b"one"))]);
    let second = copy.change(&[("plan.md", Some(b"two")), ("more.md", Some(b"more"))]);
    put(&fx.repo, "bob", vec![write("bob.md", b"meanwhile")]);
    copy.send().await;

    assert_eq!(refusal(&copy.submit(&second).await.0), Code::Previous);
    let _: Accepted = ok(copy.submit(&first).await);
    copy.land();
    let _: Accepted = ok(copy.submit(&second).await);
    copy.land();
    let log = fx.repo.trunk_log(2).expect("log");
    assert!(log[0].description.contains(&second.to_string()));
    assert!(log[1].description.contains(&first.to_string()));

    let bob = fx.sftp("bob").await;
    fx.repo.rebase(&workspace("bob")).expect("rebase");
    for (path, contents) in [
        ("plan.md", "two"),
        ("more.md", "more"),
        ("bob.md", "meanwhile"),
    ] {
        let read = bob.read(format!("/vol/{path}")).await.expect("read");
        assert_eq!(read, contents.as_bytes(), "{path}");
    }
    fx.server.stop().await;
}

/// Conformance case 4: what arrived whole before the connection broke is not
/// sent again, and what was cut short is not stored.
#[tokio::test]
async fn an_interrupted_upload_carries_on_where_it_stopped() {
    let fx = Fixture::start(&["alice"]).await;
    let mut copy = Copy::of(&fx, "alice", &[]).await;
    let (small, big) = (b"small".to_vec(), vec![3_u8; 2_000_000]);
    let change = copy.change(&[("small", Some(&small)), ("big", Some(&big))]);
    let id = |contents: &[u8]| ClassifiedCid::from(RawContentId::from_content(contents));

    let mut cut = part(&id(&small), &small);
    cut.extend(part(&id(&big), &big));
    cut.truncate(1_500_000);
    let (_, status) = run(&fx, "alice", "nefs/1 put vol", cut).await;
    assert_eq!(status, 1);
    let missing = copy.missing().await;
    assert!(missing.contains(&id(&big)) && !missing.contains(&id(&small)));

    // Case 6: nothing of an incomplete change is committed.
    let before = fx.repo.trunk().expect("trunk");
    let nodes: Vec<_> = missing
        .iter()
        .filter(|m| **m != id(&big))
        .copied()
        .collect();
    let _: Stored = ok(run(&fx, "alice", "nefs/1 put vol", copy.parts(&nodes)).await);
    let (out, _) = copy.submit(&change).await;
    assert_eq!(refusal(&out), Code::Missing);
    assert!(String::from_utf8_lossy(&out).contains(&id(&big).to_string()));
    assert!(!copy.status(&change).await.pending);
    assert_eq!(fx.repo.trunk().expect("trunk"), before);

    copy.send().await;
    let _: Accepted = ok(copy.submit(&change).await);
    copy.land();
    assert_ne!(fx.repo.trunk().expect("trunk"), before);
    fx.server.stop().await;
}

#[tokio::test]
async fn a_change_that_may_not_be_made_is_refused() {
    let dir = tempfile::tempdir().expect("a directory");
    let (source, keys) = keys_for(&["alice", "bob"]);
    let (sender, _finished) = unbounded_channel();
    let repo = Arc::new(MemRepo::new());
    let access = [("alice", Role::Write), ("bob", Role::Read)];
    let server = Running::start(
        config(dir.path(), &["alice", "bob"]),
        vec![volume("vol", &repo, &access, &sender)],
        source,
    )
    .await;
    let ask = async |login: &str, command: &str, input: &[u8]| {
        let (out, _) = ssh(server.addr, login, &keys[login], command, input.to_vec()).await;
        refusal(&out)
    };
    let id = ContentId::from_canonical_bytes(b"\xa0");
    for command in ["have vol", "put vol", &format!("submit vol laptop {id}")] {
        let code = ask("bob", &format!("nefs/1 {command}"), b"").await;
        assert_eq!(code, Code::Role, "{command}");
    }
    // Bytes that are not what they are called, a line that is no part, and an
    // endless one.
    let raw = RawContentId::from_content(b"right").into();
    assert_eq!(
        ask("alice", "nefs/1 put vol", &part(&raw, b"wrong")).await,
        Code::Request
    );
    assert_eq!(
        ask("alice", "nefs/1 put vol", b"hello\n").await,
        Code::Request
    );
    assert_eq!(
        ask("alice", "nefs/1 put vol", &[b'x'; 9000]).await,
        Code::Request
    );
    for (command, code) in [
        (format!("submit vol laptop {id}"), Code::Missing),
        (format!("submit vol default {id}"), Code::Request),
        (format!("submit vol ../etc {id}"), Code::Request),
        ("submit vol laptop change".to_owned(), Code::Request),
        ("status vol default".to_owned(), Code::Request),
    ] {
        assert_eq!(
            ask("alice", &format!("nefs/1 {command}"), b"").await,
            code,
            "{command}"
        );
    }

    // A change of another version, from a commit that is none, and a node
    // that is no change.
    let good = Change {
        nefs: 1,
        base: repo.trunk().expect("trunk").to_string(),
        previous: None,
        tree: id,
        made: 0,
    };
    for (change, code) in [
        (
            Change {
                nefs: 2,
                ..good.clone()
            },
            Code::Request,
        ),
        (
            Change {
                base: "../../keys/alice".to_owned(),
                ..good.clone()
            },
            Code::Base,
        ),
        (
            Change {
                base: "ffff".to_owned(),
                ..good.clone()
            },
            Code::Base,
        ),
    ] {
        let bytes = content_addressable::ContentAddressable::canonical_form(&change);
        let bytes = bytes.expect("bytes");
        let id = ContentId::from_canonical_bytes(&bytes);
        let sent = part(&id.into(), &bytes);
        let (out, _) = ssh(server.addr, "alice", &keys["alice"], "nefs/1 put vol", sent).await;
        let reply: Reply<Stored> = line(&mut &out[..]);
        assert!(reply.ok.is_some());
        let command = format!("nefs/1 submit vol laptop {id}");
        assert_eq!(ask("alice", &command, b"").await, code, "{change:?}");
    }
    assert!(repo.workspaces().expect("workspaces").is_empty());
    server.stop().await;
}
