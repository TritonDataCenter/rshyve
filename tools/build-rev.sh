# shellcheck shell=bash
#
# The source revision and commit time a build stamps into a VMM binary.
#
# tools/remote-build.sh and tools/build-stamp.sh source this and
# tools/build-rev-test.sh tests it. The build host holds no clone,
# because the sync excludes .git, so the driver computes the values and
# passes them in the TRITON_BUILD_* variables.

# The marker for a tree holding changes that no commit holds.
DIRTY_SUFFIX="-dirty"

# Is $1 the top of a repository of its own?
#
# git walks up to a parent repository when a directory holds no .git of
# its own, and this tree sits inside other checkouts. A commit from the
# repository above looks right and names code that was never built,
# which is the failure this stamp exists to end.
is_own_repo() {
    [ "$(git -C "$1" rev-parse --show-toplevel 2>/dev/null)" = "$1" ]
}

# Print the revision of the tree at $1, or nothing.
build_rev() {
    local src="$1" rev changes
    is_own_repo "$src" || return 0
    rev="$(git -C "$src" rev-parse HEAD 2>/dev/null)" || return 0
    # rsync sends the working tree and not a commit, so untracked files
    # and submodule changes reach the build host. status.showUntrackedFiles
    # and diff.ignoreSubmodules can hide both, so the flags decide what
    # counts as dirty and not the local configuration. A status that
    # cannot be read counts as changed.
    if ! changes="$(git -C "$src" status --porcelain \
        --untracked-files=normal --ignore-submodules=none 2>/dev/null)" ||
        [ -n "$changes" ]; then
        rev="$rev$DIRTY_SUFFIX"
    fi
    printf '%s' "$rev"
}

# Is $1 an abbreviated or full object name, with an optional dirty
# marker?
#
# The value is spliced into a command a remote root shell parses, so
# the test covers the whole value: `grep` answers for a line, and a
# multi-line value whose first line is hex would pass it.
is_object_name() {
    # A range in a bracket follows the locale, and en_US.UTF-8 puts
    # upper case letters inside a-f.
    local LC_ALL=C
    local core="${1%"$DIRTY_SUFFIX"}"
    case "$core" in
        '' | *[!0-9a-f]*) return 1 ;;
    esac
    # git abbreviates to 7 digits and lengthens the name when 7 is
    # ambiguous. 40 is a full SHA-1 name.
    [ "${#core}" -ge 7 ] && [ "${#core}" -le 40 ]
}

# Print when the revision $2 of the tree at $1 was committed, as
# YYYYMMDDTHHMMSSZ, or nothing. The commit time and not the build time:
# one source gives one stamp.
build_time() {
    local src="$1" rev="${2:-}"
    is_own_repo "$src" || return 0
    is_object_name "$rev" || return 0
    # log.showSignature puts a signature report above the date.
    TZ=UTC git -C "$src" -c log.showSignature=false log -1 --format=%cd \
        --date=format-local:%Y%m%dT%H%M%SZ "${rev%"$DIRTY_SUFFIX"}" \
        2>/dev/null || return 0
}

is_build_time() {
    [[ "$1" =~ ^[0-9]{8}T[0-9]{6}Z$ ]]
}

# Print the shell lines that give the stamp variables the values for
# the revision $2 of the tree at $1. A variable with no value is unset,
# so the stamp of an earlier build does not stay in the shell.
#
# The caller reads the revision once and passes it in: a second reading
# could name a commit that arrived in between.
#
# The lines are parsed by a shell, here or on the build host, so every
# value has passed a rule that admits no quote.
build_stamp_exports() {
    local src="$1" rev="${2:-}" time
    if ! is_object_name "$rev"; then
        echo "unset TRITON_BUILD_REV TRITON_BUILD_TIME"
        return 0
    fi
    printf "export TRITON_BUILD_REV='%s'\n" "$rev"
    time="$(build_time "$src" "$rev")"
    if is_build_time "$time"; then
        printf "export TRITON_BUILD_TIME='%s'\n" "$time"
    else
        echo "unset TRITON_BUILD_TIME"
    fi
}
