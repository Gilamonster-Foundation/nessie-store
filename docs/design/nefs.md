# Design: nefs, a versioned volume mounted over SSH

**Status:** phase 1 is implemented. The later phases below are design only.

```
sshfs -p 2222 alice@files.example.com:/notes ~/notes
```

## Problem

A shared folder has no history and no authors, and two writers overwrite each other. A git
repository has both, but only for people and tools that run git. nefs gives a folder that any
program can open, where every save is a commit under the name of whoever made it, and where two
writers never block each other.

## Decisions

1. **Speak SSH, serve SFTP.** Stock `sshfs` mounts it and every SFTP client reads it, with no
   client code of ours. Beside it the server answers a few commands of a client that keeps its
   own copy and works offline (`nessie_tree::wire`). There is no shell, no other command and no
   forwarding.
2. **GitHub keys are the identity.** The SSH user name is a GitHub login. The offered key must
   be one that GitHub publishes for that login. An allowlist comes first.
3. **Git on disk.** A volume's history is a bare git repository, so ordinary git tools read it.
4. **`jj-lib` above git, pinned to one exact version, behind our own trait.** It supplies a
   working copy that is a commit, stable change ids, conflicts recorded inside commits and an
   operation log. No other crate may name a `jj-lib` type. A script in CI enforces that.
5. **Every login has its own workspace.** Nobody sees another writer's half-written file.
6. **The server lands changes.** A merge loop rebases each finished change onto the trunk and
   fast-forwards the trunk to it. Trunk history is linear, one commit per finished change.
7. **A conflict is data, and it does not last.** Git stops a merge at a conflict. A server
   merging for many clients cannot, and a file server cannot hand a client conflict markers. So
   the merge loop lands the conflicting change as its author saved it, then adds one commit of
   its own that keeps both versions as files. Every version is in trunk history, and after a
   pass no workspace holds a conflict.

## What a mount is

`/` lists the volumes the login has a role on. `/<volume>` is that login's workspace: the
trunk plus the login's own unlanded work.

- **Saving.** A write lands in a spool directory on the server's disk before it returns. After
  `quiet_secs` with no write (120 by default) the server commits what changed as one change,
  authored by the login, and wakes the merge loop.
- **Landing.** The loop rebases the change onto the trunk. If it is clean, the trunk moves to it
  by compare-and-swap.
- **Reconciling.** If the change conflicts, it lands anyway, as two commits and one move of the
  trunk. The first is the change exactly as its author saved it. The second is the volume's own
  and settles each conflicted path:
  - Both sides hold a file: the first to land keeps the name, and the other is written beside it
    as `plan.conflict-<login>-<UTC time>.md`.
  - One side removed the path and the other changed it: the changed file stays.

  Nobody is refused and nobody waits. To merge the two by hand, edit one file and delete the
  other.
- **A save in the spool counts.** Before the loop rebases a workspace it takes that login's
  saves out of the spool and into the working copy, so a save made before the trunk moved
  conflicts with it like any other. A working copy that conflicts is committed and reconciled
  at once, without waiting for `quiet_secs`.
- **Following.** After a landing the loop rebases every other workspace, so other people's
  commits appear in a mount with nobody asking.
- **Ignored files.** `.DS_Store`, `._*`, editor swap and backup files and the like stay in the
  spool, so applications keep working, and are never committed.
- **Resuming.** The workspace belongs to the login, not the connection. A dropped connection or
  a restarted server resumes it, and a save from before a restart is committed without the
  login returning.

It is not fully POSIX. There are no hard links, no locks and no extended attributes. Symlinks
and the executable bit are kept. Owners and most mode bits are not.

## Identity

- A login that is not on the allowlist is refused before any key is fetched.
- The key set is cached on disk. It is refreshed when it is an hour old, or when an offered key
  is not in it. If GitHub cannot be reached the cached keys keep working. A login with no cache
  is refused.
- A change in a login's key set is logged with the old and new fingerprints.
- Roles are `read` and three that may write (`write`, `merge`, `admin`), which phase 1 treats
  alike. A volume the login has no role on looks exactly like one that does not exist.

The weakness is plain: whoever takes over a GitHub account on the allowlist gets its volumes.
The allowlist and the log narrow that. They do not remove it.

## One writer per volume

`jj-lib` lets concurrent operations merge afterwards. A spike showed that this is a safety net
and not a way to run: unserialized writers left orphaned heads and conflicted bookmarks. So every
mutation of a volume goes through one thread, and **one process serves a volume directory**. Two
daemons on one volume diverge. Run one replica.

## Maintenance

Every operation adds to `jj-lib`'s operation log and index (about 22 KB each in the spike). A
timer prunes each volume to its last 1,000 operations and runs `git gc`, so the image needs
`git`. Without pruning a busy volume fills its disk.

## Where the pieces are

| Crate | Role |
| ----- | ---- |
| `nessie-repo` | the repository contract and its types |
| `nessie-repo-mem` | the in-memory reference implementation |
| `nessie-repo-conformance` | the suite every implementation passes |
| `nessie-repo-jj` | git-backed volumes through the pinned `jj-lib`, with the writer thread |
| `nessie-merge` | the merge loop and the maintenance wake |
| `nessie-workspace` | the spool, the quiet period and the ignore rules, as a file system |
| `nessie-sshd` | the SSH server: login, SFTP, refusals |
| `nessie-store` | the `[sshd]` and `[[volume]]` configuration, and `volume import` |

On disk, under `data_dir`:

```
volumes/<name>/git/              the bare git repository (the history)
volumes/<name>/jj/               jj-lib's operation log and index
sshd/ssh_host_ed25519_key        the host key
sshd/keys/<login>                the cached key sets
sshd/spool/<volume>/<login>/     saved and not yet committed
```

All of it must persist. Losing the spool loses what was saved in the last quiet period.

## Import

`nessie-store volume import --name <volume> --from <path or URL> [--branch main]` seeds a new
volume from one branch of a git repository, with its history. It is one way and runs once,
before the daemon serves the volume. Files arrive as git stores them. **A Git LFS file is
served as its pointer file.** Nothing is smudged.

## Limits of phase 1

- Reconciling has one built-in rule, keep both. Rules a volume writes for itself are phase 2.
- A file still open for writing when someone else's change to it lands does not conflict. When
  it is closed it is committed on top and replaces the other version, which stays in history.
- A file's modified time moves at the next tick after a landing rewrote it, up to five seconds
  later. An editor that checks the time before it saves then warns. One that does not puts the
  old text back over the new. Both are still in history.
- A conflict the server cannot reduce to two sides and a base stays in its workspace: the path
  shows as an empty file that cannot be read until its owner saves over it.
- Files are held whole in memory while they are read from or committed to a volume.
- There is no push to a remote. The trunk is in the volume's git directory only.
- A deleted GitHub account keeps its cached keys. Remove the login from the allowlist.
- SFTP has no change notification. Other people's commits show on the next directory read.
- The volume is plain text on the server's disk.

## Later phases

| Phase | Work |
| ----- | ---- |
| 2 | reconciliation rules a volume writes for itself, an admin role, a control directory, `exec` commands, undo from the operation log, `land = "client"` and `"review"`, a two-way git bridge, read-only revision paths |
| 3 | short-lived SSH certificates for agents, signed with the owner's key, and a checkout-and-sync mode for sandboxes with no FUSE |
| 4 | append-only volumes and a messages volume built on them |
| 5 | composite volumes published as immutable generations |
| 6 | a native content-addressed backend in place of git, and an NFS face for pods |

The configuration already takes the keys of the later phases and refuses the values that are
not implemented, by key and value, at startup.

## Risks

- **`jj-lib` is pre-1.0.** Releases are monthly and break call sites. The pin and the narrow
  trait contain that. An upgrade is one pull request that moves the pin and passes the suite.
- **Auto-commit turns accidents into history.** Deleting a folder in a file manager lands on the
  trunk after the quiet period. It is recoverable from git history, and undo is phase 2.
- **Rebasing rewrites commit ids on the way to the trunk.** A change keeps its change id. Landed
  commits never change.
- **`sshfs` on macOS** needs a third-party FUSE layer and is lightly maintained.

---

Model: claude-fable-5-2 | Harness: Claude Code | Operator: Shawn Hartsock | Time: 03:18 EST | Date: 2026-12-31
