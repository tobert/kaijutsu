#!/bin/sh
# Whether each kernel.db is at the schema floor, so that a build without the
# migration ladder opens it. Reads only (`mode=ro`); needs sqlite3 3.37+.
#
#   contrib/check-schema-floor.sh <path/to/kernel.db>...
#
# Prints PASS, SKIP or FAIL with each reason, per path. Exits 1 on any FAIL.
# auth.db and buffers.db have no migration ladder here and are not concerned.
#
# The shape rules are `crates/kaijutsu-kernel/src/kernel_db/floor/check.sql`,
# the same text the kernel runs; run this script from a checkout.

marker='schema-floor-v1'
last_migrating_commit='db675a253'
rules="$(dirname "$0")/../crates/kaijutsu-kernel/src/kernel_db/floor/check.sql"

[ "$#" -gt 0 ] || { echo "usage: $0 <kernel.db>..." >&2; exit 2; }
[ -r "$rules" ] || { echo "cannot read the floor rules at $rules" >&2; exit 2; }
command -v sqlite3 >/dev/null || { echo "sqlite3 is not installed" >&2; exit 2; }

# A read-only query. `%`, `?` and `#` are URI syntax and must be escaped.
query() {
    uri="file:$(printf '%s' "$1" | sed 's/%/%25/g; s/?/%3f/g; s/#/%23/g')?mode=ro"
    printf '%s\n' "$2" | sqlite3 -batch -bail -noheader "$uri" 2>&1
}

status=0
for db in "$@"; do
    if [ ! -f "$db" ]; then
        echo "FAIL $db: no such file"
        status=1
        continue
    fi
    if ! tables=$(query "$db" "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'"); then
        echo "FAIL $db: cannot read it: $tables"
        status=1
        continue
    fi
    has() { printf '%s\n' "$tables" | grep -qx "$1"; }
    if [ -z "$tables" ]; then
        echo "PASS $db: empty; a new database is at the floor"
        continue
    fi
    if ! has contexts && { has credentials || has file_buffers; }; then
        echo "SKIP $db: not a kernel.db (auth.db or buffers.db); the floor does not concern it"
        continue
    fi
    if ! reasons=$(query "$db" "$(cat "$rules")"); then
        echo "FAIL $db: cannot check it: $reasons"
        status=1
        continue
    fi
    recorded=""
    if has kernel_migrations; then
        if ! recorded=$(query "$db" "SELECT 1 FROM kernel_migrations WHERE name = '$marker'"); then
            echo "FAIL $db: cannot check it: $recorded"
            status=1
            continue
        fi
    fi
    if [ -z "$recorded" ]; then
        reasons=$(printf 'the floor marker %s is missing\n%s' "$marker" "$reasons")
    fi
    if [ -z "$reasons" ]; then
        echo "PASS $db"
        continue
    fi
    status=1
    printf '%s\n' "$reasons" | while IFS= read -r reason; do
        [ -n "$reason" ] && echo "FAIL $db: $reason"
    done
    echo "  open it once with a build of commit $last_migrating_commit, then check again"
done
exit "$status"
