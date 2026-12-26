#!/bin/sh
# Whether a kernel.db is at the schema floor, so that a build without the
# migration ladder opens it. Reads only (`mode=ro`); needs the sqlite3 CLI.
# Run it as the user the service runs as.
#
#   sh check-schema-floor.sh <path/to/kernel.db>
#
# Prints PASS (exit 0) or FAIL with each reason (exit 1).

marker='schema-floor-v1'
last_migrating_commit='db675a253'
legacy_tables='casts cast_slots context_characters judge_shadows council_voice_skips approval_identity_config approval_reviewer_delegations approval_reviewer_delegation_events llm_defaults'

[ "$#" -eq 1 ] || { echo "usage: $0 <kernel.db>" >&2; exit 2; }
db=$1
[ -f "$db" ] || { echo "FAIL $db: no such file"; exit 1; }

# `%`, `?` and `#` are URI syntax and must be escaped.
uri="file:$(printf '%s' "$db" | sed 's/%/%25/g; s/?/%3f/g; s/#/%23/g')?mode=ro"
query() {
    sqlite3 -batch -noheader -cmd '.timeout 5000' "$uri" "$1" 2>&1
}
unreadable() { echo "FAIL $db: cannot read it: $1"; exit 1; }

tables=$(query "SELECT name FROM sqlite_master WHERE type = 'table'") || unreadable "$tables"
has() { printf '%s\n' "$tables" | grep -qx "$1"; }

status=0
fail() { echo "FAIL $db: $1"; status=1; }

recorded=""
if has kernel_migrations; then
    recorded=$(query "SELECT 1 FROM kernel_migrations WHERE name = '$marker'") || unreadable "$recorded"
fi
[ -n "$recorded" ] || fail "the floor marker $marker is missing"
for table in $legacy_tables; do
    if has "$table"; then fail "the old table $table is still there"; fi
done

if [ "$status" -eq 0 ]; then
    echo "PASS $db"
else
    echo "  open it once with a build of commit $last_migrating_commit, then check again"
fi
exit "$status"
