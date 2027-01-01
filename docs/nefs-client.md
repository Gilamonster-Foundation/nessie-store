# nefs: a volume on your own machine

`nefs` shows a versioned volume as a folder on your machine. What you change is kept there and sent when there is a
network. There are two ways:

- **A plain folder** (Linux and macOS). Every file is on your disk. Reading, listing and saving are as fast as your
  disk and never wait for a network.
- **A mounted drive** (macOS). Every name is there at once, and a file is fetched when it is first read. You choose how
  much of your disk it may use. See [A mounted drive](#a-mounted-drive).

It needs Linux or macOS, the `ssh` program, and a login on the server. If `ssh HOST` needs options, put them in
`~/.ssh/config`, or pass them with `--ssh "ssh -p 2222"`.

```
cargo install nessie-nefs
nefs clone alice@host notes ~/notes    fetch the volume `notes`
nefs watch ~/notes                     keep it in step, until stopped
nefs sync ~/notes                      one pass, now
nefs status ~/notes                    what waits to be sent, and what is in the way
```

If you have more than one machine, give each its own name with `--name` when you clone.

## What to expect

- **Offline.** Each pass of `watch` records what changed as one change, with or without a network. Changes wait in the
  folder and land in order when the server can be reached. `nefs status` says how many wait and since when.
- **The same file changed in two places.** Both versions become files. Yours gets a name like
  `plan.conflict-alice-20270101T080223Z.md`. If you saved it several times offline, only your last version is kept
  there.
- **A file you are still writing** is left alone until it has been quiet for two seconds.
- **Ignored files.** Files that match a `.gitignore` in the folder stay with you, and so do editor backups, swap files
  and what Finder leaves behind. Another git repository inside the folder is not sent. Neither are empty folders.
- **Names.** If the volume has two names that differ only in case, a disk that ignores case can hold one of them.
  `nefs status` lists the other.
- **Read-only logins** can fetch. What they write stays on their machine, and `nefs status` says that it was refused.

Everything `nefs` remembers is in `.nefs-local` at the top of the folder. Do not delete it while changes wait:
they may exist nowhere else. Two programs cannot sync one folder at the same time. Stopping `nefs` at any moment is
safe, and the next pass carries on.

## A mounted drive

```
nefs clone --cache 20 alice@host notes ~/notes    fetch the names, and keep at most 20 GB of files
nefs mount ~/notes                                show the volume, until stopped
nefs pin ~/notes papers/2027                      always keep this directory here
nefs unpin ~/notes papers/2027
nefs status ~/notes
```

Nothing else has to be installed, and no administrator password is needed: `nefs` is an NFS server for this one
machine, and macOS mounts it. Finder shows it with the other drives.

- **Offline**, everything that was read before or is pinned can be read, and everything can be listed, written, moved
  and deleted. Reading a file that is not here is an error at once.
- **Over its limit**, `nefs` removes the files that were not used for longest. What has not reached the server, and what
  is pinned, always stays.
- **What you save** is in the volume about two seconds after the last write, and on its way to the server. It survives
  a crash of `nefs`. What a `.gitignore` names stays on your machine, and `nefs status` keeps listing it.
- **While it is not mounted** the folder is empty, and nothing can be saved in it. What the drive remembers is beside it,
  in `.NAME.nefs`. Do not delete that while changes wait.
- Finder tags and other extended attributes stay on your machine. A git repository cannot be made inside the drive.
- A file is held in memory while it is read, all of it.

On an M1 Mac with a volume of 93,000 files: the first fetch of the names took 14 seconds, listing a directory of
62,000 files 1 second, and the same with sizes and dates 23. Copying 3,000 files in took 4 seconds.

## Limits

- In a plain folder every file of the volume is on your disk.
- `watch` looks at every file in each pass. For a volume of 90,000 files that is about half a second of work, every ten
  seconds unless `--every` says otherwise.
- In a plain folder, a program that saves in the same instant in which `nefs` replaces that file can lose that save.

The contract between `nefs` and the server is documented in `nessie_tree::wire`.

Model: claude-opus-5-6 | Harness: Claude Code | Operator: Shawn Hartsock | Time: 06:15 EST | Date: 2027-01-01
