#!/usr/bin/env bash
# check-jj-boundary.sh — keep jj-lib behind one crate.
#
# jj-lib's API changes between minor releases and the workspace pins it to one
# exact version. That is only affordable while a single crate, nessie-repo-jj,
# depends on it and none of its types leak out. Two invariants:
#
#   1. no crates/*/Cargo.toml other than nessie-repo-jj's names jj-lib or any
#      other jj-* crate
#   2. no line in crates/nessie-repo-jj/src/ that starts a public item (`pub fn`,
#      `pub struct`, `pub enum`, `pub type`, `pub use`, `pub trait`, a `pub`
#      field, ...) mentions `jj_lib`
#
# Invariant 2 reads one line at a time. A jj-lib type that is imported under a
# short name and then used in a public signature is not seen here; review and
# `cargo doc` are the check for that.
#
# Mirrored by `just boundary-check`, the pre-push hook, and the ci.yml lint job.
set -euo pipefail

cd "$(dirname "$0")/.."   # repo root
OWNER="nessie-repo-jj"
fail=0

# 1. Only the owner may depend on a jj-* crate. Comments are dropped first. A
#    name is a jj-* crate when `jj-` starts a word, which `nessie-repo-jj` and
#    anything named after it do not.
for manifest in crates/*/Cargo.toml; do
  [ "$manifest" = "crates/$OWNER/Cargo.toml" ] && continue
  if hits=$(sed 's/#.*//' "$manifest" | grep -nE '(^|[^A-Za-z0-9_-])jj-[a-z0-9]'); then
    echo "jj-boundary: $manifest names a jj-* crate; only $OWNER may depend on jj-lib:" >&2
    echo "$hits" | sed 's/^/    /' >&2
    fail=1
  fi
done

# 2. No jj_lib in the owner's public items. `pub` followed by a space is a
#    public item or field; `pub(crate)` and narrower are not.
if hits=$(grep -rnE '^[[:space:]]*pub[[:space:]].*jj_lib' "crates/$OWNER/src"); then
  echo "jj-boundary: a public item of $OWNER mentions jj_lib:" >&2
  echo "$hits" | sed 's/^/    /' >&2
  fail=1
fi

if [ "$fail" -ne 0 ]; then
  echo "jj-boundary: jj-lib has leaked out of $OWNER (see above)" >&2
  exit 1
fi
echo "jj-boundary: jj-lib stays inside $OWNER"
