#!/usr/bin/env python3
"""Compact Cap'n Proto ordinals, closing the holes left by removed declarations.

Cap'n Proto requires method and field ordinals to be sequential with no holes,
which is why retiring a method leaves a `retiredNN @NN ()` stub. A flag day is
the one moment those stubs can go, because renumbering shifts every later
ordinal, which is safe only when every binary is rebuilt together and the
`bindKernel` wire version refuses the ones that were not.

Ordinals are NOT in file order: a new method is written where it belongs to a
reader and given the next free number. This works in ORDINAL order and keeps
every surviving declaration's relative position, so the only ordinals that move
are the ones after a hole.

The handshake is never touched: `World`, which carries `bindKernel` and its
wire version check, and the `TraceContext` and `Identity` structs its methods
pass. A client built from any older schema must still reach them by the same
ordinals.

Usage:
    compact-capnp-ordinals.py <file.capnp> --all [--check] [--drop-retired]
    compact-capnp-ordinals.py <file.capnp> <Name> [--check] [--drop-retired]

--all            every top-level interface and struct outside the handshake
--check          report and exit 1 if anything would change
--drop-retired   also delete `retiredNN @NN ();` stubs and the comment on them

Each `Next free ordinal: N` comment is brought up to date with its body.
"""

import re
import sys


# Declarations whose ordinals are part of the handshake and never move.
FROZEN = {"World", "TraceContext", "Identity"}


def find_body(text: str, name: str) -> tuple[int, int]:
    """Return (start, end) offsets of a top-level declaration's body, braces excluded."""
    m = re.search(rf"^(?:interface|struct) {re.escape(name)}\b[^{{]*\{{", text, re.MULTILINE)
    if not m:
        raise SystemExit(f"interface or struct {name} not found")
    start = m.end()
    depth = 1
    i = start
    while i < len(text):
        c = text[i]
        if c == "{":
            depth += 1
        elif c == "}":
            depth -= 1
            if depth == 0:
                return start, i
        elif c == "#":  # comment to end of line; braces inside are not syntax
            nl = text.find("\n", i)
            i = len(text) if nl == -1 else nl
            continue
        i += 1
    raise SystemExit(f"{name} is not closed")


# A method or field declaration: indentation, an identifier, then @N. Anchored to a line
# start so an `@N` inside a comment or a nested group is never matched.
METHOD = re.compile(r"^(\s+)([A-Za-z_][A-Za-z0-9_]*) @(\d+)\b", re.MULTILINE)
# A retired stub with the comment lines directly on it, section rules excepted.
RETIRED_LINE = re.compile(
    r"(?:^[ \t]*#(?![ \t]*(?:===|──)).*\n)*^[ \t]*retired\d+ @\d+ \(\);[ \t]*\n",
    re.MULTILINE,
)


# The comment each interface keeps for whoever adds its next method.
NEXT_FREE = re.compile(r"(Next free ordinal: )\d+")

# A declaration nested in another one; its ordinals are numbered on their own.
NESTED = re.compile(r"^[ \t]+(?:struct|interface) (\w+)\b[^{\n]*\{", re.MULTILINE)


def split_nested(body: str):
    """Replace nested declarations with placeholders; return them beside the body."""
    nested = []
    while True:
        m = NESTED.search(body)
        if not m:
            return body, nested
        depth = 1
        i = m.end()
        while depth:
            if i >= len(body):
                raise SystemExit(f"{m.group(1)} is not closed")
            if body[i] == "#":
                i = body.index("\n", i)
                continue
            depth += {"{": 1, "}": -1}.get(body[i], 0)
            i += 1
        nested.append((m.group(1), body[m.start():i]))
        body = body[:m.start()] + f"\0{len(nested) - 1}\0" + body[i:]


def compact_body(name: str, body: str, drop_retired: bool):
    """Return the renumbered body and its `(ident, old, new)` changes."""
    body, nested = split_nested(body)

    if drop_retired:
        body, dropped = RETIRED_LINE.subn("", body)
        if dropped:
            body = re.sub(r"\n{3,}", "\n\n", body)

    # (ordinal, ident) in ORDINAL order: the numbering's own order, which is
    # not the file's.
    found = [(int(m.group(3)), m.group(2)) for m in METHOD.finditer(body)]
    found.sort()

    remap = {old: new for new, (old, _) in enumerate(found)}
    changes = [
        (f"{name}.{ident}", old, remap[old]) for old, ident in found if remap[old] != old
    ]

    # Rewrite in one pass so a method that takes another's old number cannot
    # clobber it (a sequential search-and-replace would).
    def sub(m: re.Match) -> str:
        indent, ident, old = m.group(1), m.group(2), int(m.group(3))
        return f"{indent}{ident} @{remap[old]}"

    body = METHOD.sub(sub, body)
    body = NEXT_FREE.sub(lambda m: f"{m.group(1)}{len(found)}", body)

    for index, (inner, block) in enumerate(nested):
        opening = block.index("{") + 1
        renumbered, inner_changes = compact_body(
            f"{name}.{inner}", block[opening:-1], drop_retired
        )
        changes += inner_changes
        body = body.replace(f"\0{index}\0", block[:opening] + renumbered + "}")
    return body, changes


def compact(text: str, name: str, drop_retired: bool):
    start, end = find_body(text, name)
    body, changes = compact_body(name, text[start:end], drop_retired)
    return text[:start] + body + text[end:], changes


def main() -> int:
    args = [a for a in sys.argv[1:] if not a.startswith("--")]
    every = "--all" in sys.argv
    if len(args) != (1 if every else 2):
        raise SystemExit(__doc__)
    path = args[0]
    check = "--check" in sys.argv
    drop = "--drop-retired" in sys.argv

    text = open(path).read()
    if every:
        names = re.findall(r"^(?:interface|struct) (\w+)", text, re.MULTILINE)
        names = [n for n in names if n not in FROZEN]
    else:
        names = [args[1]]
        if names[0] in FROZEN:
            raise SystemExit(f"{names[0]} is frozen: its ordinals are part of the handshake")

    out = text
    total = 0
    for name in names:
        out, changes = compact(out, name, drop)
        total += len(changes)
        for ident, old, new in changes:
            print(f"  {ident}: @{old} -> @{new}")
    print(f"{total} ordinal(s) change")

    if check:
        return 1 if (total or out != text) else 0
    open(path, "w").write(out)
    print(f"wrote {path}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
