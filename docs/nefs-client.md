# nefs: a volume as a local folder

`nefs` keeps a versioned volume as a plain folder on your machine. Reading, listing and saving are as fast as your
disk and never wait for a network. What you change is sent when there is one.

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

## Limits

- Every file of the volume is on your disk. There is no partial copy yet.
- `watch` looks at every file in each pass. For a volume of 90,000 files that is about half a second of work, every ten
  seconds unless `--every` says otherwise.
- A program that saves in the same instant in which `nefs` replaces that file can lose that save.

The contract between `nefs` and the server is documented in `nessie_tree::wire`.

Model: claude-opus-5-6 | Harness: Claude Code | Operator: Shawn Hartsock | Time: 03:41 EST | Date: 2027-01-01
