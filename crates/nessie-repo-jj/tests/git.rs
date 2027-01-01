//! What only this implementation promises: the volume's `git` directory is an
//! ordinary git repository, checked here with the `git` command line.

mod common;

use common::TempDir;
use nessie_repo::{Edit, LandOutcome, Repo, RepoError, Verdict, WorkspaceId};
use nessie_repo_jj::{JjConfig, JjRepo};
use std::io::Cursor;
use std::path::Path;
use std::process::Command;

/// Run git on the repository at `dir` and return what it printed. Panics if git fails.
fn git(dir: &Path, args: &[&str]) -> String {
    let out = common::git_in(dir).args(args).output().expect("run git");
    let (stdout, stderr) = (
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    assert!(out.status.success(), "git {args:?} failed: {stderr}");
    format!("{stdout}{stderr}").trim().to_owned()
}

/// Whether the test can run. Says so when it cannot.
fn have_git(test: &str) -> bool {
    let found = Command::new("git").arg("--version").output().is_ok();
    if !found {
        eprintln!("skipping {test}: git is not on PATH");
    }
    found
}

fn ws(login: &str, name: &str) -> WorkspaceId {
    WorkspaceId::new(login, name).expect("valid workspace id")
}

/// Save one file and finish the change.
fn change(repo: &JjRepo, id: &WorkspaceId, path: &str, contents: &[u8], description: &str) {
    let edit = Edit::Write {
        path: path.parse().expect("valid path"),
        contents: Box::new(Cursor::new(contents.to_vec())),
        executable: false,
    };
    repo.apply(id, vec![edit]).expect("apply");
    repo.finish(id, description).expect("finish");
}

fn land(repo: &JjRepo, id: &WorkspaceId) {
    repo.rebase(id).expect("rebase");
    let trunk = repo.trunk().expect("trunk");
    let outcome = repo.land(id, &trunk).expect("land");
    assert!(
        matches!(outcome, LandOutcome::Landed { .. }),
        "{id} should land, got {outcome:?}"
    );
}

#[test]
fn the_trunk_is_an_ordinary_git_branch() {
    if !have_git("the_trunk_is_an_ordinary_git_branch") {
        return;
    }
    let dir = TempDir::new("git");
    let volume = dir.path().join("volume");
    let repo = JjRepo::init(&volume, JjConfig::default()).expect("init");
    let (alice, bob) = (ws("alice", "laptop"), ws("bob", "desk"));
    repo.open_workspace(&alice).expect("open");
    repo.open_workspace(&bob).expect("open");
    change(&repo, &alice, "a.txt", b"a", "add a.txt");
    change(&repo, &bob, "b.txt", b"b", "add b.txt");
    land(&repo, &alice);
    land(&repo, &bob);

    let git_dir = volume.join("git");
    let server = "nessie-store <nessie-store@localhost>";
    assert_eq!(
        git(
            &git_dir,
            &["log", "--format=%an <%ae>|%cn <%ce>|%s", "main"]
        ),
        format!(
            "bob <bob@users.noreply.github.com>|{server}|add b.txt\n\
             alice <alice@users.noreply.github.com>|{server}|add a.txt\n\
             {server}|{server}|create volume"
        ),
        "one commit per landing, authored by its login and committed by the server"
    );
    assert_eq!(
        git(&git_dir, &["rev-list", "--merges", "--count", "main"]),
        "0",
        "the trunk is linear"
    );
    assert_eq!(
        git(&git_dir, &["rev-parse", "main"]),
        repo.trunk().expect("trunk").to_string(),
        "git's branch and the volume's trunk are the same commit"
    );
    assert_eq!(
        git(&git_dir, &["symbolic-ref", "HEAD"]),
        "refs/heads/main",
        "HEAD follows the trunk, so a clone checks it out"
    );
    assert_eq!(
        git(&git_dir, &["ls-tree", "--name-only", "main"]),
        "a.txt\nb.txt"
    );

    // A workspace that holds a conflict adds nothing git can see as a branch.
    change(&repo, &bob, "shared.txt", b"bob's", "bob's shared.txt");
    change(
        &repo,
        &alice,
        "shared.txt",
        b"alice's",
        "alice's shared.txt",
    );
    land(&repo, &alice);
    let conflicted = repo.rebase(&bob).expect("rebase");
    assert_eq!(conflicted.conflicts.len(), 1, "bob now holds a conflict");
    assert_eq!(
        git(
            &git_dir,
            &["for-each-ref", "--format=%(refname)", "refs/heads/"]
        ),
        "refs/heads/main",
        "only the trunk is a branch"
    );
    assert_eq!(
        git(&git_dir, &["fsck", "--no-dangling", "--no-progress"]),
        "",
        "git fsck finds nothing to say"
    );

    let remote = dir.path().join("remote.git");
    git(dir.path(), &["init", "--quiet", "--bare", "remote.git"]);
    let remote_arg = remote.to_str().expect("a UTF-8 temporary path");
    git(&git_dir, &["push", "--quiet", remote_arg, "main"]);
    assert_eq!(
        git(&remote, &["rev-parse", "main"]),
        repo.trunk().expect("trunk").to_string(),
        "a plain git remote takes the trunk"
    );
}

/// A landing moves the git branch by compare-and-swap. When git does not have
/// the branch where the volume last saw it, the landing fails and the volume's
/// trunk stays put. Opening the volume again takes git's value.
#[test]
fn a_landing_git_refuses_changes_nothing_and_a_reopen_follows_git() {
    if !have_git("a_landing_git_refuses_changes_nothing_and_a_reopen_follows_git") {
        return;
    }
    let dir = TempDir::new("cas");
    let repo = JjRepo::init(dir.path(), JjConfig::default()).expect("init");
    let (alice, bob) = (ws("alice", "laptop"), ws("bob", "desk"));
    repo.open_workspace(&alice).expect("open");
    repo.open_workspace(&bob).expect("open");
    change(&repo, &alice, "a.txt", b"a", "add a.txt");
    change(&repo, &bob, "b.txt", b"b", "add b.txt");
    let before = repo.trunk().expect("trunk");
    let bobs = repo
        .open_workspace(&bob)
        .expect("state")
        .pending
        .expect("bob has a pending change")
        .commit;

    // Git's branch moves behind the volume's back, to a commit git holds.
    let git_dir = dir.path().join("git");
    git(
        &git_dir,
        &["update-ref", "refs/heads/main", &bobs.to_string()],
    );

    let ops = repo.operations(usize::MAX).expect("operations").len();
    let refused = repo.land(&alice, &before);
    assert!(
        matches!(refused, Err(RepoError::Backend(_))),
        "a landing git refuses is a backend error, got {refused:?}"
    );
    assert_eq!(
        repo.trunk().expect("trunk"),
        before,
        "the volume's trunk is not left ahead of git"
    );
    assert_eq!(
        repo.operations(usize::MAX).expect("operations").len(),
        ops,
        "and nothing was recorded"
    );
    assert_eq!(git(&git_dir, &["rev-parse", "main"]), bobs.to_string());

    drop(repo);
    let repo = JjRepo::open(dir.path(), JjConfig::default()).expect("open");
    assert_eq!(
        repo.trunk().expect("trunk"),
        bobs,
        "a reopened volume takes the trunk from git"
    );
    let bob_now = repo.open_workspace(&bob).expect("state");
    assert_eq!(bob_now.pending, None, "what git already has is landed");
    assert_eq!(bob_now.base, bobs);
    assert_eq!(repo.trunk_log(usize::MAX).expect("log").len(), 2);

    land(&repo, &alice);
    assert_eq!(
        git(&git_dir, &["rev-parse", "main"]),
        repo.trunk().expect("trunk").to_string(),
        "and landing works again"
    );
    assert_eq!(git(&git_dir, &["symbolic-ref", "HEAD"]), "refs/heads/main");
}

/// Pruning is what lets git drop what the forgotten operations alone kept
/// alive: here, the earlier states of a working copy.
#[test]
fn pruning_lets_git_drop_the_commits_nothing_leads_to() {
    if !have_git("pruning_lets_git_drop_the_commits_nothing_leads_to") {
        return;
    }
    let dir = TempDir::new("prune");
    let repo = JjRepo::init(dir.path(), JjConfig::default()).expect("init");
    let alice = ws("alice", "laptop");
    repo.open_workspace(&alice).expect("open");
    let save = |contents: &[u8]| {
        let edit = Edit::Write {
            path: "f".parse().expect("valid path"),
            contents: Box::new(Cursor::new(contents.to_vec())),
            executable: false,
        };
        let saved = repo.apply(&alice, vec![edit]).expect("apply");
        saved.working_copy.commit.to_string()
    };
    let (first, _, last) = (save(b"one"), save(b"two"), save(b"three"));
    let git_dir = dir.path().join("git");
    let holds = |commit: &str| {
        let found = common::git_in(&git_dir)
            .args(["cat-file", "-e", commit])
            .output()
            .expect("run git");
        found.status.success()
    };
    assert!(holds(&first), "before pruning, git holds every state");

    let pruned = repo.prune(0).expect("prune");
    assert_eq!(pruned.operations, 5, "create, open and three saves");
    assert!(!holds(&first), "the first save is gone from git");
    assert!(holds(&last), "the working copy is not");
    let mut content = Vec::new();
    let mut reader = repo
        .read(&alice, &"f".parse().expect("valid path"))
        .expect("read");
    std::io::Read::read_to_end(&mut reader, &mut content).expect("read to the end");
    assert_eq!(content, b"three");
    assert_eq!(
        git(&git_dir, &["fsck", "--no-dangling", "--no-progress"]),
        ""
    );
    assert_eq!(git(&git_dir, &["symbolic-ref", "HEAD"]), "refs/heads/main");
}

/// Regression: `trunk_log` reported an empty author for every commit with no
/// parent, taking it for the volume's own first commit. A history that git
/// brought in starts with somebody's commit.
#[test]
fn a_history_git_brought_in_keeps_its_authors() {
    if !have_git("a_history_git_brought_in_keeps_its_authors") {
        return;
    }
    let dir = TempDir::new("git-import");
    let (source, volume) = (dir.path().join("source"), dir.path().join("volume"));
    std::fs::create_dir_all(&source).expect("mkdir");
    git(&source, &["init", "--quiet", "--initial-branch=main"]);
    let carol = [
        "-c",
        "user.name=Carol",
        "-c",
        "user.email=carol@example.com",
    ];
    git(
        &source,
        &[
            &carol[..],
            &["commit", "--quiet", "--allow-empty", "-m", "first"],
        ]
        .concat(),
    );

    drop(JjRepo::init(&volume, JjConfig::default()).expect("init"));
    let from = source.display().to_string();
    git(
        &volume.join("git"),
        &[
            "fetch",
            "--quiet",
            &from,
            "+refs/heads/main:refs/heads/main",
        ],
    );
    let repo = JjRepo::open(&volume, JjConfig::default()).expect("open");
    let log = repo.trunk_log(usize::MAX).expect("log");
    let told: Vec<(&str, &str)> = log
        .iter()
        .map(|c| (c.author.as_str(), c.description.trim()))
        .collect();
    assert_eq!(told, [("Carol", "first")]);
}

/// Regression: a commit was authored at the time its workspace was opened, or
/// last finished, and not when the change itself was finished. A login that
/// connected last week and saved today got last week's date in `git log`.
#[test]
fn a_change_is_authored_when_it_is_finished() {
    if !have_git("a_change_is_authored_when_it_is_finished") {
        return;
    }
    let dir = TempDir::new("git-author-time");
    let volume = dir.path().join("volume");
    let repo = JjRepo::init(&volume, JjConfig::default()).expect("init");
    let alice = ws("alice", "laptop");
    repo.open_workspace(&alice).expect("open");
    // Git keeps whole seconds, so the two moments must be in different ones.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let before_the_change = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("a clock after 1970")
        .as_secs();
    change(&repo, &alice, "a.txt", b"a", "add a.txt");
    land(&repo, &alice);

    let authored: u64 = git(&volume.join("git"), &["log", "-1", "--format=%at", "main"])
        .parse()
        .expect("a time");
    assert!(
        authored >= before_the_change,
        "authored at {authored}, before the change was made at {before_the_change}"
    );
}

/// Whatever the verdict, each side of a reconciled conflict is a file in the
/// trunk's history that plain git can read back byte for byte, and the two
/// commits say who made which.
#[test]
fn every_side_of_a_reconciled_conflict_is_in_git_history() {
    if !have_git("every_side_of_a_reconciled_conflict_is_in_git_history") {
        return;
    }
    let dir = TempDir::new("reconciled");
    let volume = dir.path().join("volume");
    let repo = JjRepo::init(&volume, JjConfig::default()).expect("init");
    let (alice, bob) = (ws("alice", "laptop"), ws("bob", "desk"));
    repo.open_workspace(&alice).expect("open");
    repo.open_workspace(&bob).expect("open");
    change(
        &repo,
        &alice,
        "plan.md",
        b"where both began",
        "start the plan",
    );
    land(&repo, &alice);
    repo.rebase(&bob).expect("rebase");
    change(&repo, &bob, "plan.md", b"bob's plan", "bob's plan");
    change(&repo, &alice, "plan.md", b"alice's plan", "alice's plan");
    land(&repo, &alice);
    repo.rebase(&bob).expect("rebase");

    // The verdict that keeps the least: the trunk's side, and no sibling.
    let verdicts = vec![("plan.md".parse().expect("path"), Verdict::TakeTrunk)];
    let trunk = repo.trunk().expect("trunk");
    let landed = repo.reconcile(&bob, &trunk, verdicts, "reconcile plan.md");
    assert!(
        matches!(landed, Ok(LandOutcome::Landed { .. })),
        "{landed:?}"
    );

    let git_dir = volume.join("git");
    let show = |rev: &str| git(&git_dir, &["show", &format!("{rev}:plan.md")]);
    assert_eq!(show("main"), "alice's plan", "the verdict");
    assert_eq!(show("main~1"), "bob's plan", "the incoming side, as saved");
    assert_eq!(show("main~2"), "alice's plan", "the trunk's side");
    assert_eq!(show("main~3"), "where both began", "the base");
    assert_eq!(
        git(&git_dir, &["log", "--format=%an | %s", "-n", "3", "main"]),
        "nessie-store | reconcile plan.md\nbob | bob's plan\nalice | alice's plan"
    );
    assert_eq!(
        git(&git_dir, &["fsck", "--no-dangling", "--no-progress"]),
        "",
        "git fsck finds nothing to say"
    );
}
