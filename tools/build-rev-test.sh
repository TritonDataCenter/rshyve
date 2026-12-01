#!/usr/bin/env bash
#
# Test the revision rule in tools/build-rev.sh.
#
# The rule decides what a shipped binary says it was built from, and it
# has failed twice: a git that answered for the repository above the
# tree, and a status that local configuration made blind. Both are
# asserted here.

set -euo pipefail

TOOLS="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
# shellcheck source=tools/build-rev.sh
. "$TOOLS/build-rev.sh"

# mktemp answers a symlinked path on macOS, and git reports the real
# one, so the comparison in build_rev needs the resolved path.
tmp="$(cd "$(mktemp -d)" && pwd -P)"
trap 'rm -rf "$tmp"' EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }

outer="$tmp/outer"
mkdir -p "$outer"
git init -q "$outer"
git -C "$outer" config user.email ci@example.com
git -C "$outer" config user.name ci
: > "$outer/tracked"
git -C "$outer" add tracked
git -C "$outer" commit -q -m one
head="$(git -C "$outer" rev-parse HEAD)"

got="$(build_rev "$outer")"
[ "$got" = "$head" ] || fail "a clean tree: wanted $head, got '$got'"

# A tree the build host will see with changes must say so, whatever the
# local configuration chooses to report.
printf 'x\n' > "$outer/untracked"
git -C "$outer" config status.showUntrackedFiles no
got="$(build_rev "$outer")"
[ "$got" = "$head$DIRTY_SUFFIX" ] ||
    fail "a hidden untracked file: wanted $head$DIRTY_SUFFIX, got '$got'"
rm "$outer/untracked"
git -C "$outer" config --unset status.showUntrackedFiles

printf 'x\n' > "$outer/tracked"
got="$(build_rev "$outer")"
[ "$got" = "$head$DIRTY_SUFFIX" ] ||
    fail "a changed file: wanted $head$DIRTY_SUFFIX, got '$got'"
git -C "$outer" checkout -q -- tracked

# A directory that is not a repository has no revision. git answers for
# the repository above it, which names code that was never built.
inner="$outer/inner"
mkdir -p "$inner"
got="$(build_rev "$inner")"
[ -z "$got" ] ||
    fail "a directory that is not a repository reported '$got'"

for good in \
    3a40bd9 \
    3a40bd9f \
    "3a40bd9$DIRTY_SUFFIX" \
    0123456789abcdef0123456789abcdef01234567; do
    is_object_name "$good" || fail "rejected the object name '$good'"
done

for bad in \
    '' \
    3a40bd \
    3a40bd9g \
    main \
    HEAD \
    "3a40bd9$DIRTY_SUFFIX$DIRTY_SUFFIX" \
    '3a40bd9 ' \
    '3a40bd9;rm -rf /' \
    '3a40bd9
rm -rf /' \
    0123456789abcdef0123456789abcdef012345678; do
    ! is_object_name "$bad" || fail "accepted '$bad' as an object name"
done

# The rule is the same in every locale: a UTF-8 one sorts B inside a-f.
for locale in C en_US.UTF-8; do
    ! (LC_ALL="$locale" is_object_name abcdefB) 2>/dev/null ||
        fail "accepted upper case as an object name under $locale"
done

# The time is the commit's, in UTC whatever zone the builder is in.
GIT_COMMITTER_DATE='2026-11-21T09:39:16-05:00' \
    git -C "$outer" commit -q --allow-empty -m two
head="$(git -C "$outer" rev-parse HEAD)"
got="$(TZ=Asia/Tokyo build_time "$outer" "$head")"
[ "$got" = 20261121T143916Z ] ||
    fail "the commit time: wanted 20261121T143916Z, got '$got'"
[ "$(build_time "$outer" "$head$DIRTY_SUFFIX")" = "$got" ] ||
    fail "a changed tree lost the commit time"
[ -z "$(build_time "$inner" "$head")" ] ||
    fail "a directory that is not a repository reported a time"
[ -z "$(build_time "$outer" --all)" ] ||
    fail "took a git option as a revision"

for bad in '' 2026-11-21T14:39:16Z 20261121T143916 '20261121T143916Z;id'; do
    ! is_build_time "$bad" || fail "accepted '$bad' as a time"
done

got="$(build_stamp_exports "$outer" "$head")"
want="export TRITON_BUILD_REV='$head'
export TRITON_BUILD_TIME='20261121T143916Z'"
[ "$got" = "$want" ] || fail "the exports: got '$got'"

# The time belongs to the revision the caller read, not to whatever HEAD
# is when the time is asked for.
GIT_COMMITTER_DATE='2026-11-22T00:00:00Z' \
    git -C "$outer" commit -q --allow-empty -m three
[ "$(build_stamp_exports "$outer" "$head")" = "$want" ] ||
    fail "a commit that arrived later changed the stamp of an earlier one"

# A shell that built one tree and then evals the stamp of a tree with no
# revision must not keep the first stamp.
(
    eval "$want"
    eval "$(build_stamp_exports "$inner" "$(build_rev "$inner")")"
    [ -z "${TRITON_BUILD_REV+set}${TRITON_BUILD_TIME+set}" ]
) || fail "an earlier stamp stayed in the shell"
(
    eval "$want"
    eval "$(build_stamp_exports "$outer" 0123456789abcdef0123456789abcdef01234567)"
    [ -z "${TRITON_BUILD_TIME+set}" ]
) || fail "an earlier commit time stayed beside a commit with none"

echo "build-rev: PASSED"
