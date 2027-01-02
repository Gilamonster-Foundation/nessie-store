# Changelog

All notable changes to nessie-store are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/), and this project adheres to
[Semantic Versioning](https://semver.org/).

## [Unreleased]

### Fixed
- **`nefs status` says "no changes waiting" only when every file was sent.** It also said so above a list of files that
  were saved since the last pass. It no longer fails when its reader stops early, as `grep -q` does.

## [0.6.0] — 2027-01-01

A volume can be used from a laptop that is sometimes offline, as a plain folder or, on macOS, as a mounted drive. The
server keeps a second copy of the trunk's files under `trees/` once a client has asked for it. Everything else on disk
is unchanged. The `Repo` contract gained a method, so an implementation of it outside this repository needs it.

### Added
- **`nessie-tree`: the trunk as a content-addressed tree.** `Trees::publish` stores the tree of the trunk beside the
  git history, in the on-disk blob store: one id names every file, and each directory and file is fetched and
  checked by its own id. It starts from the last published commit, so the cost grows with the change.
- **`nessie-sshd`: a client can fetch a volume's trunk by content.** `ssh HOST nefs/1 root VOLUME trunk` answers with
  the trunk commit and the root of its tree, and `ssh HOST nefs/1 get VOLUME` sends the bytes of the ids on its
  input. This is the read half of the contract for a client that works offline from its own copy. The contract is in
  `nessie_tree::wire`, and version 1 does not change from now on. A volume's first `root` stores every file
  of the trunk a second time, under `trees/` in the data directory. Every other command is still refused.
- **`nessie-sshd`: a client can send changes made to its own copy.** `nefs/1 have` says which nodes and contents the
  server lacks, `put` stores them, `submit` takes one change, and `status` says which changes have landed. A change
  is taken whole or not at all, and once however often it is sent. It lands under the login of the SSH key, and meets
  the trunk from the commit the client worked from. Its id is in the description of the commit that landed it, and
  the client's own time beside it. Each copy has a workspace of its own, named by the client.
- **`nessie-nefs`: `nefs`, a volume as a plain local folder.** `nefs clone`, `sync`, `watch` and `status`. The files are
  ordinary files, so work goes on without a network. What changed is sent over the system's `ssh` when there is one,
  and the folder is then brought up to the trunk. Nothing that waits to be sent is ever removed, and no file is
  replaced that changed since the last pass. Linux and macOS. See [docs/nefs-client.md](docs/nefs-client.md).
- **`nessie-nefs`: a volume as a mounted drive on macOS.** `nefs clone --cache GB` fetches only the names, and `nefs mount`
  shows the volume. A file is fetched when it is first read, and files that were not used for long are removed when the
  drive takes more room than it may. `nefs pin` keeps a directory here. Work goes on without a network. Nothing has to
  be installed: the drive is an NFS server on the loopback address, for one mount only.
- **`nessie-workspace`: `Mount::while_still` and `unflushed`.** For a repository that moves its own working copies.
- **`nessie-cas-disk`: `put_replaceable`** stores a blob without waiting for the disk, for what can be fetched again.
- **`nessie-tree`: `diff` compares two trees, and `Trees::submit` takes a change made to one.**
- **`nessie-repo`: `describe` and `CommitId::from_hex`.** The first was private to `nessie-workspace`.

### Fixed
- **`nessie-repo-jj`: a volume imported from a repository with submodules can be read.** One submodule made every listing
  of its directory fail. The volume has nothing of a submodule, so its path is now empty.
- **`nessie-nfsserve`: the cost of an NFS request no longer grows with the requests of the last minute.** Each one
  looked at all of them, so a directory of 62,000 files listed with their details took three minutes of CPU.

### Changed
- **`nessie-workspace`: emptying a file no longer reads it first, and `fsync` no longer holds up other calls.** On macOS
  it now promises what `fsync` does on a local disk there.
- **`nessie-workspace`: a file that somebody else's change rewrote gets a new modified time.** It used to keep the time
  the mount was opened, so an editor could not tell that its buffer was out of date.
- **`nessie-repo`: `Repo::submit` takes a change made away from the volume.** It is given the trunk commit the author
  worked from and what they had already submitted from there, and meets the trunk from that point. A path changed on
  both sides is a conflict, and nothing newer is overwritten. `RepoError` gains `Busy`. This breaks implementors of
  `Repo`, which gain one method.

## [0.5.1] — 2027-01-01

Two people can edit one file and both edits are kept. The on-disk formats are unchanged. The `Repo` contract gained
methods, so an implementation of it outside this repository needs them.

### Fixed
- **A conflict no longer strands a change or hides a file.** In 0.5.0 a change that conflicted with the trunk
  stayed in its workspace, its file showed as zero bytes and could not be read, and saving over it discarded
  the other version. Now the merge loop lands the change anyway. It goes onto the trunk exactly as its author
  saved it, and the volume adds one commit of its own that settles each conflicted path. When both sides hold
  a file, the first to land keeps the name and the other is written beside it as
  `plan.conflict-<login>-<UTC time>.md`. When one side removed the path, the changed file stays. Every version
  is in trunk history, and after a merge pass no workspace holds a conflict. A conflict with more than two
  sides still waits for its owner.
- **`ls -l` over SFTP shows a symbolic link as one.** The display line began with `-`, so a directory of links
  looked like a directory of files. The attributes were already right, so a mount was not affected.
- **A save still in the spool no longer replaces someone else's change.** A save waits in the spool for
  `quiet_secs` before it is committed. In 0.5.0, when another login's change to the same file landed in that
  time, the save was committed afterwards on top of it and replaced it, with no conflict. Two logins editing
  one file within `quiet_secs` of each other usually ended this way. The merge loop now flushes a workspace's
  mount just before it rebases the workspace, so the two conflict and both are kept. A working copy that
  conflicts is committed and reconciled at once. A file still open for writing at that moment is not covered.
- **A commit message counts only what the commit changes.** A file that was written and removed again before the
  change was finished was counted and named, such as the temporary file Finder saves through. A change that was
  finished twice before it landed named only what the second part changed.

### Changed
- **`nessie-repo`: `Repo::diff` and `Repo::read_at` read commits.** `diff` gives the files that differ between two
  commits, and `read_at` opens a file as one commit holds it. `RepoError` gains `UnknownCommit`. This breaks
  implementors of `Repo`, which gain two methods.
- **`nessie-repo`: `Repo::reconcile` lands a conflicted change with a verdict per path.** The verdicts are
  `Verdict::KeepBoth`, `TakeTrunk` and `TakeIncoming`. The landing and the verdict commit are one operation
  and one move of the trunk, so the trunk never rests on the unsettled change. This breaks implementors of
  `Repo`, which gain one method.
- **`nessie-merge`: `pass` takes the time and `Report` gains `reconciled`.** The time goes into the sibling
  file's name. `Report::conflicted` now lists only the changes the pass could not settle.
- **`nessie-merge`: `pass` and `run` take a `flush` callback, and `nessie-sshd` gains `Server::flusher`.** The
  callback is called with each workspace just before its rebase. `Server::flusher` is what a daemon passes.
- **`nessie-repo`: a conflict carries what each side held.** `Conflict` gains `sides`: what the base, the trunk and
  the incoming change hold at the conflicted path, each a file, a link, a directory or nothing. The new
  `Repo::read_side` reads one side's bytes. `nessie-repo-mem` and `nessie-repo-jj` both report them, and the
  conformance suite checks them. A conflict that does not come down to those three sides reports none. This
  breaks implementors of `Repo`, which gain one method.

## [0.5.0] — 2026-12-31

Versioned volumes over SSH: a `[[volume]]` with an `[sshd]` table is a folder that stock `sshfs` mounts, where
every save becomes a git commit under the GitHub login that made it. Seven new crates. The minimum Rust version
is 1.97.1.

### Added
- **`nessie-repo`: the contract for a volume's history.** One `Repo` trait and its types. Each client works in
  its own workspace, whose working copy is a commit rewritten as files are saved. Finished changes land on a
  linear trunk by compare-and-swap, fast-forward only. A rebase that cannot combine two edits records a conflict
  in the commit and blocks nobody. Every change is one entry in an operation log. No implementation that stores
  anything yet: `nessie-repo-mem` is the in-memory reference, and `nessie-repo-conformance` is the suite every
  implementation must pass.
- **`nessie-repo-jj`: the git-backed volume history.** `JjRepo` implements `Repo` with `jj-lib` 0.48.0 over a
  bare git repository. A volume is one directory: `git`, which any git tool can read, and `jj`, which holds the
  workspaces and the operation log. The trunk is the only branch in git. It moves only when a change lands, by
  compare-and-swap on the git reference, so each landing is one commit authored by its login and committed by
  the server. Workspaces have no checkout on disk. Conflicts are stored in the commit, and merging is jj's, so
  edits to different lines of one file combine. One writer thread per volume serializes callers. `prune` needs
  the `git` executable, for `git gc`.
- **`scripts/check-jj-boundary.sh`: `jj-lib` stays behind one crate.** The check fails if any crate other than
  `nessie-repo-jj` depends on a `jj-*` crate, or if a public item of `nessie-repo-jj` mentions `jj_lib`. It runs
  in `just check`, the pre-push hook and the CI lint job.
- **`nessie-merge`: the landing loop for a volume.** One pass rebases every workspace onto the trunk and lands each
  finished change that is clean, one at a time, so the trunk stays a line. The change finished first wins a
  contested file. A conflicted change is reported and left for its owner, and blocks nobody. A workspace whose
  storage fails is reported once and skipped. The loop wakes on a channel, and a maintenance wake prunes the
  operation log. `land = "trunk"` is the only policy served: `client` and `review` are refused by name.
- **`nessie-workspace`: a file-system view of one workspace.** A `Mount` maps the calls a file server receives
  (`open`, `read`, `write`, `rename`, `remove`, `mkdir`, `symlink`, `set_attrs`) onto a `Repo`. Writes land in a
  local spool directory and return. A flush folds the spool into the working copy with one `Repo::apply`, and a
  quiet period with no writes ends in a flush and a `Repo::finish`. An editor's "write a temporary file, rename it
  over the target" save costs the repository nothing until the flush. Editor and desktop debris and anything a
  `.gitignore` excludes stays in the spool and is never committed. A new mount over an existing spool carries on
  where the old one stopped.
- **`nessie-sshd`: an SSH server that serves SFTP only, over volume workspaces.** `/` lists the volumes a login has
  a role on and `/<volume>/...` is that login's workspace, served through a `Mount`. Logins are public keys only:
  the login must be on an allowlist, and its keys come from a `KeySource` (`GitHubKeys` reads
  `https://github.com/<login>.keys`), cached under the data directory so a source that is down locks nobody out.
  A shell, a command, a forwarded port and every other subsystem are refused with a reply. A read role cannot
  change anything, and a volume without a role does not exist for that login. The server ticks every mount, which
  flushes and finishes changes after a quiet period, and closes the files of a connection that drops. At start it
  reopens every spool an earlier run left on disk, so a save from before a restart is committed without waiting
  for its login to return. Not wired into the daemon yet.
- **`[sshd]` and `[[volume]]`: versioned volumes over SFTP, in the daemon.** Each `[[volume]]` is a git-backed
  history under `data_dir/volumes/<name>` with its own merge loop. The `[sshd]` face serves them all: the SSH
  user name is a GitHub login, each login works in its own workspace, its saves are committed after `quiet_secs`
  with no write, and clean changes land on the trunk as one commit each, authored by the login. A stock `sshfs`
  mounts it. `land = "client"` and `"review"`, `commit` other than `"auto"`, `mode = "append-only"`, `bridge`,
  `backend = "cas"` and per-login access tables are refused at startup by name. One process per volume
  directory: two writers on one volume diverge.
- **`nessie-store volume import`: seed a versioned volume from a git repository.** One branch, with its history,
  one way, once, before the daemon first serves the volume. Git LFS files are served as their pointer files.
- **`deploy/nefs/` and `docs/design/nefs.md`.** A configuration and a short guide for serving versioned volumes
  over SSH with no ZFS, and the design with its limits.

### Fixed
- **`nessie-repo-jj`: the first commit of an imported history keeps its author.** `trunk_log` reported an empty
  author for any commit with no parent. It now does so only for commits the server itself authored.
- **`nessie-repo-jj`: a change is authored when it is finished.** Its author date was the time the workspace
  was opened or last finished, so `git log` could show a save under a date days before it was made.

### Changed
- **The image holds `git` and exposes 2222.** Versioned volumes keep their history in git and their maintenance
  runs `git gc`. The entrypoint no longer creates a ZFS pool when the configuration it finds does not use the
  `zfs` backend, so that container runs without `--privileged`.
- **The minimum Rust version is 1.97.1** (was 1.96). `jj-lib` 0.48.0, the pinned library the git-backed volume
  history will use, needs it. `rust-toolchain.toml` and the Dockerfile's builder image move with it.

### Documentation
- **`docs/DEPLOY_K8S.md`: durable content store + S3 face with no ZFS.** Config, the unprivileged non-root
  Deployment differences, what the digest-keyed S3 face does and does not accept, and a curl smoke test, from a
  verified k3s deployment of v0.4.4.

## [0.4.4] — 2026-11-02

Pins survive a restart and S3 writes can pin; S3 `ListObjectsV2`; NFS hard links; Trident discovery fixes.

### Added
- **Pins survive a restart (#137).** With `[cas] backend = "disk"`, `POST|DELETE
  /cas/v1/roots/{digest}` persist before replying: the pin set is a `Tree` stored in the
  CAS, and `<path>/refs/roots` names it (written temp + rename). Startup reloads it and
  **refuses to start** if the ref cannot be read back (unparseable, tree missing or
  corrupt); delete `refs/roots` to start with no pins. A ref that was renamed into place
  but whose directory sync failed is in force and reported as "published, durability
  unconfirmed"; a retry confirms it. Pin changes, `lru` eviction passes and scrub's
  removal of a corrupt blob (re-verified under the lock) share one lock.
  REAPI uploads are not pins.
- **S3 writes can become pins (#137).** `[s3] pin_on_put = true` pins every PutObject;
  by default a PutObject pins only when it sends `x-amz-meta-nessie-pin: true`. The write
  and its pin run as one step under the pin lock, and a pin that cannot be recorded
  fails the PutObject.
  `DeleteObject` unpins (`204` whether or not it was pinned) and never deletes bytes:
  `lru` reclaims them later. Bulk `DeleteObjects` stays declined.
- **S3 `ListObjectsV2` (#129).** Lists sha2-256 blobs as `cas/{xx}/{hex}` keys in
  lexicographic order with `prefix`, `max-keys` (cap 1000), `start-after` and continuation
  tokens. `delimiter` answers `501`. `LastModified` is the epoch: a CAS keeps no mtime.
- **NFSv3 `LINK` (#114).** Hard links work on the embedded NFS server, and `PATHCONF`/`FSINFO`
  advertise them. READDIRPLUS cookies now come from the entry name, so a listing stays
  correct when the directory changes between pages.

### Changed
- `nessie_s3::build_service` takes a built `NessieS3` (so the daemon can attach pins).
- The peer API answers `CapacityExceeded` with `507`: a pin the store cannot record
  (full `write_only` node) was a `201`, a blob `PUT` past capacity was a `500`.

### Fixed
- **Trident `ontap-nas` discovery (#114).** SVM records list their `aggregates`, and the
  data NFS interface carries `state` and `enabled`; without them Trident refused the
  backend or dropped the LIF.
- **Scrub stays within `scrub_bytes_per_pass` (#147).** After pending restores spend the
  budget, the live scan verifies nothing more that pass.

## [0.4.3] — 2026-11-02

mTLS honours agent-mesh revocation; macOS wheels return (`macos-latest`).

### Added
- **mTLS honours agent-mesh revocation (#155).** `[tls] revocation_log` points at the
  operator's revocation log. A revoked agent, or a chain outside the current generation,
  fails the handshake on the peer API, REAPI and the peer client, and every request is
  re-judged: an open inbound connection is refused on its next request, and the peer
  client makes a fresh, fully verified handshake per request, so a server revoked in
  *your* log is refused on the next fetch or push. A configured log that is missing,
  unreadable or rolled back refuses everyone. `identity show` prints the log's counter
  and generation. Needs `agent-mesh-protocol` 0.8.3.

### Changed
- **TLS session resumption is off for mTLS, both directions, and the peer client no longer
  pools connections.** A resumed handshake skips certificate verification, so it would
  have bypassed revocation. Cost: one handshake per peer request.
- REAPI over mTLS now serves through the same acceptor as the peer API (axum-server)
  instead of a hand-rolled accept loop.

## [0.4.2] — 2026-11-01

### Fixed
- **`nessie-mtls` and `nessie-store` 0.4.1 did not build from crates.io.** The workspace took
  `rustls` without its `std` feature; inside the workspace another crate enabled it, but the
  published `nessie-mtls` built alone and lost `ServerConfig::builder_with_provider`. `rustls`
  now names `std` explicitly. 0.4.1 is on crates.io for every crate except these two.

## [0.4.1] — 2026-11-01

mTLS with agent-mesh keys on the peer API, REAPI and S3 faces, off by default (`[tls] mtls`).

### Added
- **mTLS with agent-mesh keys, end to end (#149).** Peer API on `[tls] peer_listen` and
  `https://` peers (#151), REAPI client certificates and S3 server TLS with a pinnable
  fingerprint (#152), and the operator walkthrough [docs/MTLS.md](docs/MTLS.md) (#153):
  `identity issue` / `show` / `export-client-cert`, `authorized_keys`, `[tls] mtls = true`.
  The mTLS peer client is https-only and never follows redirects. **Revocation is not yet
  honoured** (#155, v0.4.2).
- **`nessie-mtls`: agent-mesh node identity, certificate and verifier (#150).** A node's
  identity is an agent-mesh `AgentKey` (`<data_dir>/identity/agent.seed`, `agent.chain.json`,
  `binding.json`; issued by `nessie-store identity issue`). Its self-signed ed25519 certificate
  carries the signed `CertChain` and `GitHubBinding` in one extension
  (`2.25.8763957256297098986`). `MeshVerifier` implements both rustls verifier traits and admits
  a peer only when the cert key equals the chain's agent key, the chain verifies, the binding is
  for the chain's root user, and the binding is signed by a key in `[tls] authorized_keys`
  (a missing file trusts nobody). TLS 1.3 only. Listener wiring follows in #151/#152.

## [0.4.0] — 2026-11-01

CAS on disk, a content-keyed S3 face, and static-peer sharing:
`nessie-cas-disk`, `[cas] backend = "disk"`, LRU (default) and `write_only` retention,
scrub and repair, `/cas/v1` peer routes with fetch-through and pinning, and the S3 face.
The peer API is unauthenticated in this release (lab only; mTLS is 0.4.1).

### Added
- **`write_only` acknowledges a write only after R verified copies (#139).**
  `[cas] replication_factor` is R, the total copies including this node (default 2;
  an error under `lru`). After the local write `put`/`put_keyed` push to `durable`
  peers that report `x-nessie-mode: write_only` and fail with the new
  `BackendError::Underreplicated { confirmed, required }` (S3 `503 ServiceUnavailable`,
  REAPI `UNAVAILABLE`) when fewer than R - 1 confirm; the local copy stays. A peer's
  `PUT /cas/v1/blobs` writes locally only, so mirroring never recurses. Startup refuses
  R - 1 above the number of `durable` peers, so a standalone `write_only` node now needs
  `replication_factor = 1`.

- **Scrub and repair in every maintenance pass (#140).** `CasNode::maintain_once`
  verifies up to `[cas] scrub_bytes_per_pass` bytes of local blobs (default 1 GiB; `0`
  turns the scrub off), resuming where the last pass stopped (in memory; a restart
  rescans from the start), in both modes, and reports counts in
  `MaintenanceReport::scrub()`. A corrupt blob is reclaimed under `lru` (the next read
  refetches it). Under `write_only` it is moved to
  `<path>/quarantine/<algo>/<hex>.<n>` (`ReclaimableCas::quarantine`; never deleted,
  never overwritten, never served or listed), refetched from a peer, digest-verified and
  restored through the capacity gate. Quarantined bytes are still retained, so they stay
  charged against `byte_budget` — at their real size, across restarts, and after a
  successful restore: corruption costs capacity. Credits use what was charged, never a
  corrupt file's current length. A restore that failed (no peer, no room) is retried on
  every later pass and shows as `pending_restore`, drawing on the same
  `scrub_bytes_per_pass` budget as the live scan (resuming where the last pass stopped);
  nothing is fetched for a restore the capacity gate would refuse (`pending_no_capacity`).
  A corrupt blob with an ungated re-put in flight is left for a later pass (`deferred`), so
  that write can never publish a copy nothing is charged for. A mirrored `write_only` node also
  pushes every scanned blob back to R copies with the write path's own push, so a blob a
  down peer left short is finished on the next pass. `ReclaimableCas` gains `verify`,
  `quarantine` and `iter_quarantine` (defaulted); `MaintenanceReport` variants now carry
  a `scrub` field.

### Changed
- **BREAKING: `[cas] mode` is now `lru` (default) or `write_only`; `durable` is removed (#138).**
  A config that still says `mode = "durable"` (or `"cache"`) fails to parse, naming the
  two modes. `byte_budget` is now required in both modes, and `replication_factor` is
  gone. `lru` evicts coldest-first over `byte_budget`: blobs with another known holder
  first, then sole copies (a cache may drop its only copy); pinned roots, in-flight
  writes and writes inside `gc_grace` are never evicted. `write_only` never reclaims;
  `byte_budget` is its capacity, and a write past it is refused before anything is
  committed (new `BackendError::CapacityExceeded` -> S3 `507 InsufficientStorage`,
  REAPI `RESOURCE_EXHAUSTED`). The durable mark-and-sweep (`CasStore::gc`), the
  "faces imply retain-all" switch (`CasNode::mark_face_backed`) and the Gc put-race TLA+
  model are removed.

### Added
- **`nessie-cas-disk`: a persistent `ReclaimableCas`.** Git-loose-object layout
  (digest-fanned files); a blob is written to a temp file and renamed into place before
  it is visible, temp files are swept on open, and reads are verified. Select it with
  `[cas] backend = "disk"`.
- **`[cas] backend = "mem"|"disk"` + `path`; one store behind both faces.** `CasNode`
  now holds a `CasStore<Box<dyn ReclaimableCas>>` (in-memory or `DiskCas`), and with
  `[cas]` present REAPI, S3 and retention maintenance share that single store
  (`faces::build_faces`, the entry point `main` calls). `MemActionCache` keeps result
  bodies in any shared `CasBackend` (`MemActionCache::shared`); attestations stay in
  memory. `backend = "disk"` without `path` is a config error. The daemon now refuses
  to start the S3 face while its secret is the default `nessie`.
- **S3 face accepts flat `{prefix}{sha256}` keys** (kyln's layout, no `cas/{xx}/` shard): a final segment of exactly 64 lowercase hex maps to the same digest as the sharded form; `ac/`, `raw/` and `cas.v2/` unchanged.
- **S3 object-API face over the CAS (`nessie-s3`).** A second protocol face beside
  the REAPI one, over the *same* content-addressed store: a blob written over REAPI
  gRPC is the blob an S3 client reads, because both name it by the same digest.
  Serves object keys of the form `{prefix}/cas/{xx}/{sha256-hex}` — the layout used
  by cache clients that key blobs by their own digest, bazel-remote's S3 backend
  being the one this was built against — so the S3 key *is* the digest and the face
  needs no bucket index, no name→digest table and no configuration. Three of
  `s3s`'s trait methods are implemented (`PutObject`, `GetObject`, `HeadObject`);
  the rest keep the trait's default `NotImplemented`. Writes go through
  `CasBackend::put_keyed`, so a body that does not hash to the digest in its key is
  **refused, not stored**; that makes two client misconfigurations visible as errors
  instead of silent corruption — framed `cas.v2/` objects (refused on write with a
  message naming `--s3.storage_mode uncompressed`) and non-content-addressed `ac/` /
  `raw/` keys (reported absent). Read paths report both as a plain cache *miss*, so
  a misconfigured client degrades to a cold cache rather than failing builds.
  Listing and mutable names — what a general-purpose S3 client needs — are not in
  this slice. Daemon wiring (`[s3]`) follows separately.
- **S3 face daemon wiring (`[s3]`).** The S3 object API is now servable: an `[s3]`
  config block (absent = off, present-but-`enabled = false` = staged) binds an
  `S3Service` as an axum fallback beside the ONTAP control plane, the way `[reapi]`
  spawns tonic. SigV4 credentials come from `access_key`/`secret_key`, overridable
  via `NESSIE_S3_ACCESS_KEY` / `NESSIE_S3_SECRET_KEY` so secrets stay out of the
  TOML (same rule as `admin_password`). **Both cache faces now share one backend**,
  built once in a new `faces` module: a blob written over REAPI gRPC is readable
  over S3 and vice versa, which is asserted directly rather than left to documentation
  — the previous wiring built a store per face, which would have quietly broken the
  property with every unit test still green.
- **SnapMirror live data plane (#69).** Cross-instance replication now moves real
  bytes. A new `ReplicationBackend` capability tier (`send_stream` / `receive_stream`,
  reached via `SnapshotBackend::as_replication`) is implemented by the `mem` and
  `zfs` backends (`zfs send [-i base]` / `zfs receive`, over a new streaming
  `CommandRunner` seam). A SnapMirror transfer takes a source snapshot, then streams
  it (full, or incremental from the relationship's per-pair base cursor) to the
  peer's `POST /internal/snapmirror/receive`, which applies it to the destination
  volume. The peer endpoint bypasses ONTAP Basic auth and authenticates a
  **per-peer replication token** instead. `bytes_transferred` is now honest. See
  [docs/REPLICATION.md](docs/REPLICATION.md) to run two instances, and
  `docs/design/snapmirror-data-plane.md` for the design (incl. fan-out / cascade
  topology). A two-instance integration test proves it end to end.

### Changed
- **MSRV raised to 1.96** (`rust-toolchain.toml` 1.88.0 → 1.96.1, workspace
  `rust-version` 1.88 → 1.96, builder image `rust:1.88-bookworm` →
  `rust:1.96-bookworm`). Required by `s3s` 0.16, and the reason to take it now
  rather than pin around it: under the old 1.88 ceiling the MSRV-constrained
  resolver dragged the SigV4 and checksum path down onto **release-candidate**
  crypto crates (`sha2 0.11.0-rc.3`, `hmac 0.13.0-rc.3`, `md-5 0.11.0-rc.3`, plus a
  hand-pinned `digest 0.11.0-rc.4` to make them compile together). On 1.96 all four
  resolve to final releases and the pins are gone. One new clippy lint
  (`manual_is_multiple_of`) fixed in `nessie-backend-core`; the rest of the
  workspace is unchanged and the full suite passes.

### Documentation
- **Durable-docs honesty pass.** The README now carries a machine-checked **crate
  inventory** separating *implemented* crates from *planned* ones, and a new
  `scripts/check-doc-drift.sh` gate (run by the pre-push hook and `just doc-check`)
  asserts that inventory matches `crates/` so the docs cannot silently drift. Corrected the overstated "v1.0 parity-complete" claim in
  `CLAUDE.md` to a version-anchored plan-vs-state note, and flagged SnapMirror as
  control-plane only. Added `docs/design/demand-paged-nfs-gateways.md` for the two
  experimental NFS gateways (#71).

### Fixed
- **Restart keeps young blobs inside the grace window.** `CasStore::new` seeds every
  local blob's write-time with the current clock, so after a restart `lru` eviction
  treats existing blobs as fresh for one `gc_grace` instead of as old. `new` returns
  `Result` and fails closed if enumeration fails.
- **Windows workspace build.** `nessie-nfs` is Unix-only (it relies on
  `std::os::unix`, `tokio::fs::symlink`, and AUTH_UNIX `chown`) but was not gated,
  so `cargo build/test --workspace` failed to compile on Windows (the nightly
  Windows verification). The Unix implementation now lives in a `#[cfg(unix)]`
  module; non-Unix targets get a `serve` stub returning `ErrorKind::Unsupported`,
  so the whole workspace compiles on Windows again. Verified with
  `cargo check -p nessie-nfs --target x86_64-pc-windows-msvc`.

### Planned
- Live-ZFS / Trident-on-k3s acceptance gate (incl. a real two-instance `zfs`
  replication check) — #70.
- SMB support (v0.5.0) — epic #51.

## [0.3.1] — 2026-06-26

Embedded-NFS hardening — the F1–F5 prerequisites for serving live agent
workspaces over the in-process NFS server (epic #44).

### Added
- **`nessie-nfsserve`**: a vendored, hardened fork of HuggingFace's `nfsserve`
  0.11.0 (BSD-3-Clause, preserved) as a workspace crate. Replaces the external
  `nfsserve` dependency so the embedded NFS plane can carry the F2/F3/F5 hardening
  fixes (write durability, `NFSPROC3_COMMIT`, AUTH_UNIX ownership) that the
  upstream `NFSFileSystem` trait cannot express. No behavior change in this step —
  it is the enabling refactor (airship ADR 0001: keep nessie-store self-contained).

### Fixed
- **NFS write durability (F2/F3, blockers).** The embedded NFS server no longer
  loses acknowledged writes on a crash:
  - `WRITE` now honors the client's `stable` flag and reports the **honest**
    `committed` level (`FILE_SYNC` only when the data is actually on stable
    storage, else `UNSTABLE`) instead of unconditionally claiming `FILE_SYNC`.
    `FILE_SYNC`/`DATA_SYNC` writes `fdatasync` before acknowledging.
  - `NFSPROC3_COMMIT` is now implemented (previously dispatched to
    `PROC_UNAVAIL`), so a client `fsync()` succeeds **only after** a real flush.
    `PassthroughFs::commit` fsyncs the target; unstable writes are durable after
    the following commit. New `NFSFileSystem::{write_stable, commit}` trait hooks
    (defaulting to the safe, honest behavior) carry this.
- **NFS AUTH_UNIX ownership (F5, blocker).** Files and directories created over
  the embedded NFS server are now owned by the **calling client** instead of
  landing `root:root`:
  - The parsed AUTH_UNIX credential is exposed as `nessie_nfsserve::UnixCred` and
    threaded into new `NFSFileSystem::{create_with_cred, create_exclusive_with_cred,
    mkdir_with_cred}` hooks (defaulting to the credential-less behavior).
  - `PassthroughFs` chowns each new object to the caller's uid; the group is left
    to set-GID inheritance under a mode-2775 parent (the shared pod/host workspace
    contract) and otherwise set to the caller's gid. A `SETATTR` carrying uid/gid
    now actually chowns (previously silently ignored). Chowning new objects is
    best-effort (logs if the daemon lacks `CAP_CHOWN`); the daemon must run with
    `CAP_CHOWN` (k8s `privileged: true`) to own files as arbitrary callers.
  - `deploy/config.example.toml` documents the recommended `zfs_dataset_owner` /
    `zfs_dataset_mode` (`1000:1001` / `2775`) for shared agent workspaces.
- **NFS handle aliasing across datasets (F4).** The NFS fileid is now derived
  from the `(st_dev, st_ino)` pair (mixed with SplitMix64), not `st_ino` alone, so
  a single export spanning sibling ZFS datasets — which each have an independent
  inode namespace and reuse low inode numbers — no longer aliases one clone's file
  onto another's (or returns spurious `NFS3ERR_STALE`). The fileid remains stable
  across a daemon restart, so cached client handles keep working.
- **Clone/volume mountability (F1).** `create_volume` and `create_clone` now pass
  `-o mountpoint=<srv_root>/<name>` so a freshly created volume or FlexClone lands
  under the NFS export root and is mountable from a **single** `POST` — previously
  it inherited `/<pool>/<name>` and was unreachable over NFS until a second
  `PATCH …/{uuid} {nas:{path:…}}` set a junction.

### Notes
- The cross-user ownership, crash-recovery, and two-dataset aliasing assertions
  require a real kernel NFS mount (and, for ownership, `CAP_CHOWN` / root); they
  are covered by **live/root-only** integration tests, not the hermetic CI suite.

## [0.3.0] — 2026-06-20

Host-kernel-free NFS export plane.

### Added
- **Embedded userspace NFSv3 server** (`nessie-nfs`): nessie-store serves NFS
  **itself**, in-process — **no host kernel NFS server** (`rpc.nfsd`, `exportfs`,
  `rpcbind`) required. Built on `nfsserve` (BSD-3). `PassthroughFs` exports a real
  directory tree with **stable file handles** (fileid = inode, no generation
  number, fixed `serverid`) so mounts survive a daemon restart, and a readdir that
  orders by fileid so cookies never drop/duplicate entries.
- **`[nfs]` config**: `nfs_enabled`, `nfs_listen` (default `0.0.0.0:2049`),
  `nfs_export_root` (default `/srv`), `nfs_export_name`. The daemon spawns the NFS
  server alongside the HTTP control plane.

### Changed
- When the embedded NFS server is on, the ZFS backend no longer drives the host
  kernel export table (`ZfsConfig.manage_kernel_exports = false`): no
  `/etc/exports.d/` writes, no `exportfs`.
- **Packaging dropped the host kernel NFS dependency**: `.deb` no longer depends on
  `nfs-kernel-server`, `.rpm` no longer requires `nfs-utils`, the container no
  longer installs it (and `EXPOSE`s 2049). Docker, the setup wizard, and
  `config.example.toml` enable the embedded server by default; the k8s Service +
  Deployment expose 2049 so the data plane rides the Service (no `hostNetwork`).
- Clients mount with `nfsvers=3,proto=tcp,port=2049,mountport=2049,nolock,noacl`.

### Notes
- The embedded server is NFSv3 only, with no NLM locking (`nolock`) and AUTH_UNIX
  (gate access at the network layer). Set `nfs_enabled = false` to fall back to the
  legacy host-kernel `exportfs` path.

## [0.2.1] — 2026-06-18

Cross-platform Python wheels.

### Added
- **Wheels for macOS (universal2), Linux (x86_64 + aarch64), and Windows (x64)** for
  every crate — Python developers on any OS can `pip install` any component of the stack.
- **abi3 (stable ABI)** wheels: one wheel per platform works on CPython 3.10+.

### Changed
- The `nessie-store` crate gained a default `daemon` feature; the PyO3 wheel builds
  `--no-default-features` so it ships **light** (`Config` + `identity` only — no TLS/HTTP
  stack), which keeps it small and lets it cross-compile to every platform. The daemon
  binary and the crates.io crate are unchanged (full `daemon` by default).

## [0.2.0] — 2026-06-18

The enhancement cycle.

### Added
- **PyO3 wheels for every crate** (`nessie-backend-core`, `nessie-ontap-protocol`,
  `nessie-backend-mem`, `nessie-backend-conformance`, `nessie-backend-zfs`, `nessie-store`) —
  each pip-installable with a runnable example, smoke tests, and README code examples.
- **Inside extension points**: `nessie_backend_conformance.run_all(backend)` validates a
  **Python-authored** storage backend against the conformance suite; `nessie_backend_zfs.ZfsBackend`
  accepts a Python `runner(argv)` callable so every ZFS command is routed through your code (mock,
  audit, or sudo-wrap).
- **Outside extension points**: drive the substrates from Python — `ZfsBackend` over real
  `zfs`/`zpool`, and `nessie_store.Config` to generate/validate the daemon's `config.toml` +
  `mint_identity()` for tooling.
- **Deploy artifacts**: multi-stage `Dockerfile` with a ZFS vdev-bootstrap entrypoint, a systemd
  unit + example config/environment, and `docs/DEPLOY.md`.
- **`release.yml`**: tag-triggered pipeline — crates.io publish (dep order), PyO3 wheels → PyPI,
  the daemon binary, **`.deb` + `.rpm` packages**, a GHCR image, and a GitHub Release. Every
  publish step is gated on its secret and no-ops without it. Internal path deps now carry explicit
  versions (for `cargo publish`).
- **Installers**: a `curl | sudo bash` `install.sh`, an interactive `nessie-store-setup` wizard
  (systemd), and `.deb`/`.rpm` packages (via cargo-deb / cargo-generate-rpm) that ship the unit.
- **Kubernetes / k3s deploy surface**: `deploy/k8s/` manifests (namespace, PVC, privileged
  Deployment, Service, example Secret + static PV, `kustomization.yaml`) so the GHCR image runs
  as a pod backed by a PV/PVC. `docs/DEPLOY_K8S.md` covers storage, the NFS data plane, and a
  non-ZFS control-plane-only variant.

## [0.1.0] — 2026-06-18

**Feature parity with [`netapp-sim`](https://github.com/hartsock/netapp-sim).**

A high-performance Rust ONTAP-on-ZFS daemon — a cheap ONTAP on-ramp for home and
small business. An unmodified ONTAP client (Trident/CSI, the `netapp.ontap`
Ansible collection, the `netapp-ontap` Python SDK) can drive the full workflow.

### Added
- **Backend trait stack** (`nessie-backend-core`): `VolumeBackend ⊂
  SnapshotBackend ⊂ CloneBackend`, `Capabilities`, `AccessHandle`, `BackendError`.
- **In-memory reference backend** (`nessie-backend-mem`) + a substrate-agnostic,
  capability-honest **conformance harness** (`nessie-backend-conformance`).
- **ONTAP wire layer** (`nessie-ontap-protocol`): HAL envelope, job + ONTAP-native
  error envelopes, domain→wire record mapping.
- **ZFS substrate** (`nessie-backend-zfs`): real datasets/snapshots/FlexClones over
  a `CommandRunner` seam, NFS export to `/etc/exports.d/`, with the hard-won
  invariants (idempotent mountpoint, unexport-before-destroy, busy-retry,
  path-traversal-safe export names) regression-tested. Gated `live-zfs` tier.
- **The daemon** (`nessie-store`): ONTAP REST over a pluggable backend —
  - discovery: cluster / nodes / SVM / aggregates / network LIF / jobs, with
    stable mint-once identity;
  - HTTP **Basic auth** (constant-time) + **TLS** (Vault PKI → existing →
    self-signed cert tiers);
  - **volumes** CRUD + FlexClone, **snapshots** CRUD + delta;
  - **SnapMirror** relationships + cluster peers + transfers;
  - subprocess backend calls on `spawn_blocking`.
- **PyO3 bindings** for `nessie-backend-core` → `pip install nessie-backend-core`
  (the start of the per-crate wheel pass).

### Notes
- The cross-instance binary `zfs send`/`receive` byte movement is the live-only
  data plane (the control surface is complete); it lands in the 0.2.x cycle.

[0.3.1]: https://github.com/Gilamonster-Foundation/nessie-store/releases/tag/v0.3.1
[0.3.0]: https://github.com/Gilamonster-Foundation/nessie-store/releases/tag/v0.3.0
[0.2.1]: https://github.com/Gilamonster-Foundation/nessie-store/releases/tag/v0.2.1
[0.2.0]: https://github.com/Gilamonster-Foundation/nessie-store/releases/tag/v0.2.0
[0.1.0]: https://github.com/Gilamonster-Foundation/nessie-store/releases/tag/v0.1.0
