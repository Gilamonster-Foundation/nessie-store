//! The bytes of version 1 of the contract. Clients in use depend on them, so a
//! test here that fails means the change needs a new version. It is not a reason
//! to change the expected bytes.

use content_addressable::store::MemoryStore;
use content_addressable::structures::dir_tree::Link;
use content_addressable::{ContentAddressable as _, ContentId, RawContentId};
use nessie_tree::wire::{
    Accepted, Code, Id, Landed, Missing, Part, Parts, Refusal, Reply, Root, Status, Stored, VERSION,
};
use nessie_tree::{Change, apply};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::fmt::Debug;

const COMMIT: &str = "00112233445566778899aabbccddeeff00112233";

fn node() -> ContentId {
    ContentId::from_dag_cbor_digest([7; 32])
}

fn raw_id() -> RawContentId {
    RawContentId::from_content(b"hello")
}

fn raw() -> Id {
    raw_id().into()
}

/// `text` is what `value` is written as, and it is read as `value`.
#[track_caller]
fn same<T: Serialize + DeserializeOwned + PartialEq + Debug>(value: &T, text: &str) {
    assert_eq!(serde_json::to_string(value).expect("JSON"), text);
    assert_eq!(&serde_json::from_str::<T>(text).expect("a message"), value);
}

fn ok<T>(ok: T) -> Reply<T> {
    Reply {
        nefs: VERSION,
        ok: Some(ok),
        error: None,
    }
}

#[test]
fn the_answers_are_these_bytes() {
    assert_eq!(VERSION, 1);
    let commit = || COMMIT.to_owned();
    same(
        &ok(Root {
            commit: commit(),
            root: node(),
        }),
        r#"{"nefs":1,"ok":{"commit":"00112233445566778899aabbccddeeff00112233","root":"bafyr4iaha4dqobyha4dqobyha4dqobyha4dqobyha4dqobyha4dqobyha4"}}"#,
    );
    same(&ok(Parts { parts: 2 }), r#"{"nefs":1,"ok":{"parts":2}}"#);
    same(
        &Part {
            id: raw(),
            size: Some(5),
        },
        r#"{"id":"bafkr4ihkr4ld3m4gqkjf4reryxsy2s5tkbxprqkow6fin2iiyvreuzzab4","size":5}"#,
    );
    same(
        &Part {
            id: node().into(),
            size: None,
        },
        r#"{"id":"bafyr4iaha4dqobyha4dqobyha4dqobyha4dqobyha4dqobyha4dqobyha4"}"#,
    );
    same(
        &ok(Missing {
            missing: vec![raw(), node().into()],
        }),
        r#"{"nefs":1,"ok":{"missing":["bafkr4ihkr4ld3m4gqkjf4reryxsy2s5tkbxprqkow6fin2iiyvreuzzab4","bafyr4iaha4dqobyha4dqobyha4dqobyha4dqobyha4dqobyha4dqobyha4"]}}"#,
    );
    same(&ok(Stored { stored: 2 }), r#"{"nefs":1,"ok":{"stored":2}}"#);
    same(&ok(Accepted { landed: None }), r#"{"nefs":1,"ok":{}}"#);
    same(
        &ok(Accepted {
            landed: Some(commit()),
        }),
        r#"{"nefs":1,"ok":{"landed":"00112233445566778899aabbccddeeff00112233"}}"#,
    );
    let landed = vec![Landed {
        change: node(),
        commit: commit(),
    }];
    same(
        &ok(Status {
            commit: commit(),
            pending: true,
            landed,
        }),
        r#"{"nefs":1,"ok":{"commit":"00112233445566778899aabbccddeeff00112233","pending":true,"landed":[{"change":"bafyr4iaha4dqobyha4dqobyha4dqobyha4dqobyha4dqobyha4dqobyha4","commit":"00112233445566778899aabbccddeeff00112233"}]}}"#,
    );
}

#[test]
fn the_refusals_are_these_bytes() {
    let codes = [
        (Code::Version, "version"),
        (Code::Request, "request"),
        (Code::Volume, "volume"),
        (Code::Role, "role"),
        (Code::Missing, "missing"),
        (Code::Base, "base"),
        (Code::Previous, "previous"),
        (Code::Busy, "busy"),
        (Code::Server, "server"),
    ];
    for (code, name) in codes {
        let refusal = Refusal {
            code,
            message: "why".into(),
        };
        let reply = Reply::<Stored> {
            nefs: VERSION,
            ok: None,
            error: Some(refusal),
        };
        let text = format!(r#"{{"nefs":1,"error":{{"code":"{name}","message":"why"}}}}"#);
        same(&reply, &text);
    }
}

/// What a later release may add does not stop this one.
#[test]
fn a_new_field_and_a_new_code_can_be_read() {
    let text = r#"{"nefs":1,"error":{"code":"quota","message":"full","left":0},"new":1}"#;
    let reply: Reply<Stored> = serde_json::from_str(text).expect("a message");
    assert_eq!(reply.error.expect("a refusal").code, Code::Other);
}

/// These ids are what the server compares. A client that works them out in
/// another way could send nothing.
#[test]
fn the_ids_of_a_change_and_of_a_tree_stay() {
    let mut change = Change {
        nefs: VERSION,
        base: COMMIT.into(),
        previous: None,
        tree: node(),
        made: 1_800_000_000,
    };
    assert_eq!(
        change.content_id().expect("an id").to_string(),
        "bafyr4idqlvuhaklrlmcvhksrbyzezovmttmmdikun2vzftc56bzauqynkq"
    );
    change.previous = Some(node());
    assert_eq!(
        change.content_id().expect("an id").to_string(),
        "bafyr4ifrzwskolhcaapi5uvz6boix3lb7hngzlwdpz2fplo6rwydpepwte"
    );

    let file = |exec| Link::File {
        id: raw_id(),
        size: 5,
        also: [].into(),
        exec,
    };
    let link = Link::Symlink {
        target: b"../plan.md".to_vec(),
    };
    let files = [
        ("plan.md", file(false)),
        ("bin/run", file(true)),
        ("bin/to", link),
    ];
    let files = files.map(|(path, link)| (path.parse().expect("a path"), Some(link)));
    let root = apply(&mut MemoryStore::default(), None, &files).expect("a tree");
    assert_eq!(
        root.to_string(),
        "bafyr4idqt4ggzn3b2jhfa74ptxkwqkzzr24upsbmjwznz6pywukjqbto2a"
    );
}
