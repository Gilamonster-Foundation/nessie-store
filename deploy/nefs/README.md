# Versioned volumes over SSH

A folder that stock `sshfs` mounts, where every save becomes a git commit under the GitHub
login that made it. Design and limits: [docs/design/nefs.md](../../docs/design/nefs.md).

## Run

```bash
mkdir -p data && cp config.example.toml data/config.toml    # then edit the logins
docker run -d --name nefs -p 2222:2222 -v "$PWD/data:/data" \
  ghcr.io/gilamonster-foundation/nessie-store:latest
```

With `backend = "mem"` the container needs no ZFS and no `--privileged`. From source it is
`nessie-store serve --config data/config.toml`, and `git` must be on the `PATH`.

To start a volume from an existing repository, import it once, before the first start:

```bash
nessie-store volume import --config data/config.toml --name notes --from /path/or/url --branch main
```

Git LFS files are served as their pointer files.

## What must persist

Everything is under `data_dir`. Keep all of it on one persistent volume.

| Path | Holds | If lost |
| ---- | ----- | ------- |
| `volumes/<name>/git/` | the bare git repository | the volume's history |
| `volumes/<name>/jj/` | the operation log and index | every workspace's unlanded work |
| `sshd/spool/` | saves not yet committed | up to `quiet_secs` of work |
| `sshd/keys/` | cached GitHub key sets | logins fail while GitHub is unreachable |
| `sshd/ssh_host_ed25519_key` | the host key | every client sees a changed host key |

Run **one** replica. Two processes on one volume directory diverge.

## Mount

Linux needs `sshfs`. macOS needs macFUSE and its `sshfs`, or FUSE-T.

```bash
mkdir -p ~/notes
sshfs -p 2222 <github-login>@<host>:/notes ~/notes -o reconnect,ServerAliveInterval=15
# macOS: add  -o noappledouble,volname=notes
```

The key you offer must be one GitHub lists at `https://github.com/<github-login>.keys`.
Unmount with `fusermount3 -u ~/notes` on Linux and `umount ~/notes` on macOS.

## Check

Save a file, wait `quiet_secs`, then look at the history on the server:

```bash
git --git-dir data/volumes/notes/git log --format='%h %an %s' main
```

Each save is one commit, authored by its login and committed by `nessie-store`.

---

Model: claude-fable-5-2 | Harness: Claude Code | Operator: Shawn Hartsock | Time: 03:18 EST | Date: 2026-12-31
