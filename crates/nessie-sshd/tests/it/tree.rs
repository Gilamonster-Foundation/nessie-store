//! The commands of a client with its own copy, sent with the stock `ssh`.

use crate::harness::{
    Fixture, HANG_GUARD, Running, config, keys_for, land, login_as, volume, workspace,
};
use content_addressable::structures::dir_tree::{DirNode, Link};
use content_addressable::{ClassifiedCid, ContentId, RawContentId};
use nessie_repo::{Edit, Repo};
use nessie_repo_mem::MemRepo;
use nessie_sshd::Role;
use nessie_tree::wire::{Code, Part, Parts, Reply, Root};
use russh::keys::PrivateKey;
use russh::keys::ssh_key::LineEnding;
use serde::de::DeserializeOwned;
use std::collections::BTreeMap;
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
        "nefs/0 get vol",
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
        "nefs/0 root vol trunk",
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
        "nefs/0 root vol trunk",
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
    let (out, status) = ssh(fx.server.addr, "alice", alice, "nefs/0 get vol", long).await;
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

    let (out, status) = ask("alice", "nefs/0 root vol trunk", b"").await;
    assert_eq!(status, 0, "a reader may read");
    let reply: Reply<Root> = line(&mut &out[..]);
    assert!(reply.ok.is_some());

    let hidden = ask("bob", "nefs/0 root vol trunk", b"").await;
    assert_eq!(hidden, ask("bob", "nefs/0 root nowhere trunk", b"").await);
    assert_eq!((refusal(&hidden.0), hidden.1), (Code::Volume, 1));
    let (out, _) = ask("bob", "nefs/0 get vol", b"").await;
    assert_eq!(refusal(&out), Code::Volume);

    for (command, input, code) in [
        ("nefs/1 root vol trunk", &b""[..], Code::Version),
        ("nefs/ root vol trunk", b"", Code::Version),
        ("nefs/0", b"", Code::Request),
        ("nefs/0 root vol", b"", Code::Request),
        ("nefs/0 root vol main", b"", Code::Request),
        ("nefs/0 drop vol", b"", Code::Request),
        ("nefs/0 get vol", b"../../etc/passwd\n", Code::Request),
        ("nefs/0 get vol", b"\xff\xfe\n", Code::Request),
        // A git commit named as IPLD does: an id, but not one of a tree.
        (
            "nefs/0 get vol",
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
