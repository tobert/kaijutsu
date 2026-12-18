# Console welcome stance (opt-in example)

A small welcoming stance for the console a person owns. It is an example,
not a shipped character: nothing under `contrib/` is embedded by the kernel
or installed by bootstrap or `kaijutsu-server rc reseed`. It declares no
grants and changes no roster entry.

## Opt in locally

Copy or link `create/S00-stance.kai` and `create/S00-stance.md` into an rc
directory under `/config/rc/<rc_dir>/create/` whose character runs that
directory, or make a new local rc directory and put only the binding
scripts that character needs beside them. Files below `/config/rc` that no
seed names are local-only, so reseed leaves them alone.

Using the same `S00-stance.*` names puts the stance at the start of the
`create` lifecycle. If the directory already ships a stance at that path,
replace it locally and leave a `<path>.keep` marker beside it so reseed
preserves the override. Discovery runs top-level `.kai` entries by lexical
filename order, so the entry keeps its slot and runs once;
`S00-stance.md` is companion data and never executes itself.
