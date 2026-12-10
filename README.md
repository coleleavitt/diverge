# diverge

A Rust rewrite of Gentoo Portage's `emerge`, built to behave exactly like it.

diverge reads the same configuration, repositories and installed-package
database as Portage, and produces the same output: the same merge lists,
messages, exit codes and `/var/db/pkg` records. It resolves, builds, installs
and unmerges real packages.

## Status

- **Parity.** A differential harness ([theseus](theseus/README.md)) runs
  generated cases through both Portage 3.0.83 and diverge and compares stdout,
  stderr, exit codes and the resulting filesystem byte for byte. About 98% of
  cases match. Every difference becomes a thread that is fixed with a citation
  of the Portage code it ports.
- **Speed.** On a real Gentoo system, dependency resolution is about 2–4×
  faster than emerge (for example `-pvuDN @world`: about 20 s against 55 s).
- **Use.** diverge answers read-only commands (`-p`, `-s`, `-pc`, `--info`) on
  a live system. Real installs work but are still being compared against
  Portage's records before they replace it.

Known Portage bugs are reproduced on purpose for now, so diverge stays a safe
drop-in. Two Portage crashes (bugs [612488](https://bugs.gentoo.org/612488)
and [753149](https://bugs.gentoo.org/753149)) are not reproduced.

## Build and run

```sh
cargo build --release

./target/release/diverge -pv www-client/firefox   # pretend a merge
./target/release/diverge -s firefox               # search
./target/release/diverge --info
```

diverge uses the roots given by `PORTAGE_CONFIGROOT` and `ROOT` (default
`/`). To try it on an isolated tree:

```sh
PORTAGE_CONFIGROOT=/path/to/tree ROOT=/path/to/tree ./target/release/diverge -p app-misc/hello
```

**Safety:** real merges, unmerges and other changes refuse to touch `ROOT=/`
unless `DIVERGE_ALLOW_ROOT` is set.

## Testing

```sh
bash theseus/run_tests.sh       # cargo test, fmt and the clippy ratchet
bunx theseus fixtures           # pinned parity cases against real Portage
```

Unit and integration tests are in `tests/`; the pinned differential cases are
in `tests/fixtures/theseus/`. Portage's own resolver tests are ported in
`tests/portage/` (see [docs/portage-test-inventory.md](docs/portage-test-inventory.md)).
The Portage source the harness compares against is checked out in
`research/portage/` (not tracked).

## License

GNU General Public License, version 2 (see [LICENSE](LICENSE)), the same as
Portage. Some files are derived from Portage's own code.
