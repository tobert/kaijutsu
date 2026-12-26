#!/bin/sh
# Whether kernel.db and auth.db are in a shape a build without the migration
# ladder opens. Reads only (`mode=ro`); needs the sqlite3 CLI. Run it as the
# user the service runs as.
#
#   sh check-schema-floor.sh <path/to/kernel.db> <path/to/auth.db>
#
# Prints PASS or FAIL with each reason for every path; exits 1 on any FAIL. An
# empty file passes, as the kernel accepts it, and says that it is empty.
# The rules are the kernel's and the server's own; buffers.db has none.

marker='schema-floor-v1'
tag='last-migrations'
legacy_tables='casts cast_slots context_characters judge_shadows council_voice_skips approval_identity_config approval_reviewer_delegations approval_reviewer_delegation_events llm_defaults'
required_columns='context_execution.rel_cwd'

[ "$#" -gt 0 ] || { echo "usage: $0 <kernel.db> [<auth.db>]" >&2; exit 2; }

# A read-only query of $db. `%`, `?` and `#` are URI syntax.
query() {
    uri="file:$(printf '%s' "$db" | sed 's/%/%25/g; s/?/%3f/g; s/#/%23/g')?mode=ro"
    sqlite3 -batch -noheader -cmd '.timeout 5000' "$uri" "$1" 2>&1
}
has() { printf '%s\n' "$tables" | grep -qx "$1"; }
fail() { echo "FAIL $db: $1"; bad=1; }

# Sets `bad` when an auth.db is in an old shape.
check_auth() {
    old=$(query "SELECT '\`principals\` still has its \`username\` column' FROM pragma_table_info('principals') WHERE name = 'username'
        UNION ALL SELECT '\`credentials\` has no \`role\` column that allows \`kaishd\`' FROM sqlite_master
            WHERE type = 'table' AND name = 'credentials' AND instr(sql, '''kaishd''') = 0
        UNION ALL SELECT '\`agent_enrollments\` has no \`enrolled_role\` column' FROM sqlite_master m
            WHERE type = 'table' AND name = 'agent_enrollments'
              AND NOT EXISTS (SELECT 1 FROM pragma_table_info(m.name) WHERE name = 'enrolled_role')") ||
        { fail "cannot read it: $old"; return; }
    while IFS= read -r reason; do
        [ -z "$reason" ] || fail "$reason"
    done <<REASONS
$old
REASONS
}

# Sets `bad` when a kernel.db is below the floor.
check_kernel() {
    recorded=""
    if has kernel_migrations; then
        recorded=$(query "SELECT 1 FROM kernel_migrations WHERE name = '$marker'") ||
            { fail "cannot read it: $recorded"; return; }
    fi
    [ -n "$recorded" ] || fail "the floor marker $marker is missing"
    for table in $legacy_tables; do
        if has "$table"; then fail "the old table $table is still there"; fi
    done
    for column in $required_columns; do
        found=$(query "SELECT 1 FROM pragma_table_info('${column%.*}') WHERE name = '${column#*.}'") ||
            { fail "cannot read it: $found"; return; }
        [ -n "$found" ] || fail "the column $column is missing"
    done
}

status=0
for db in "$@"; do
    bad=0
    if [ ! -f "$db" ]; then
        fail "no such file"
    elif ! tables=$(query "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'"); then
        fail "cannot read it: $tables"
    elif [ -z "$tables" ]; then
        echo "PASS $db: it holds no tables, so there is nothing to convert; check that the path is the one you meant"
        continue
    elif ! has contexts && { has principals || has credentials; }; then
        check_auth
    else
        check_kernel
    fi
    if [ "$bad" -eq 0 ]; then
        echo "PASS $db"
    else
        echo "  see docs/operating.md, \"A database too old to open\" (tag $tag)"
        status=1
    fi
done
exit "$status"
