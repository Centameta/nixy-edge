# Evidence records and evidence packs

One command builds an evidence pack for a component from real runs:

```sh
pip install -r docs/evidence/requirements.txt        # Sphinx + Sphinx-Needs, pinned
cargo install --locked cargo-llvm-cov cargo-cyclonedx # coverage and SBOM
NIXY_AGENT=<your name or agent profile> python3 scripts/evidence_pack.py wire-protocol --check
```

The pack lands in `target/evidence/<component>-<version>-<commit>/`, with a
`.tar.gz` next to it. The `Evidence` workflow builds it on pull requests that
touch the component or these files, and on every push to `main`, where the
tarball also gets a GitHub build-provenance attestation.

**What a pack is not.** It collects evidence. It does not make a component
certified, compliant, approved or qualified for anything, and nothing in this
folder may say or suggest that (no certificates, seals or badges). Every
result in a pack comes from the run that made it; never edit a pack by hand,
add results from elsewhere, or backdate anything.

## What is in a pack

| File | What it holds | Made by |
|---|---|---|
| `evidence.md` | Readable summary: identity, requirement-to-test table, hazards, limits, checks, tools | this script |
| `trace.json` | Everything in `evidence.md` as data | this script |
| `needs.json` | All records from `docs/evidence/*.rst` | Sphinx-Needs |
| `tests.log` | The `cargo test` run whose results link to requirements | cargo |
| `coverage.json`, `coverage.log` | Host line coverage of the component | cargo-llvm-cov |
| `builds.log` | Extra builds a requirement names, such as the `no_std` firmware target | cargo |
| `sbom.cdx.json` | Dependencies, CycloneDX 1.5 | cargo-cyclonedx |
| `quality-workspace.json` | The last full `scripts/quality.py` report on that machine, if one exists (with its own date) | `scripts/quality.py` |
| `manifest.json` | SHA-256 of every file above | this script |

`--check` fails the run when a requirement has no tests, a linked test failed or
no longer exists (renamed or removed), a hazard has no handling record or links
to one that does not exist, the SBOM or coverage could not be made, or a
component-level quality check failed.

## Records

Records are Sphinx-Needs directives in `docs/evidence/<component>.rst`:

- `req` (`<P>-REQ-nnn`): what the component must do. `:tests:` lists the
  checks that verify it: `<binary>::<test path>` for a cargo test (`lib` for
  unit tests, the file name for `tests/*.rs`), or `build::<name>` for a build in
  `components.json`.
- `hazard` (`<P>-HAZ-nnn`): what could go wrong in the system if the component
  misbehaved. `:mitigated_by:` names the requirements that handle it.
- `limit` (`<P>-LIM-nnn`): known problems and limits, stated plainly.

Every record has `:reviewed_by:`. It stays `none` until a person has reviewed
the record; then it names that person. An agent never fills in a person's
name. Records reviewed only by an agent say so in the text. Some standards
(ISO 26262, IEC 61508) require independent human review; a pack cannot
replace it.

## Adding a component

1. Add it to `components.json` (crate, path, records file, ID prefix, extra builds).
2. Write `docs/evidence/<component>.rst` and add it to `index.rst`.
3. Add its paths to `.github/workflows/evidence.yml` and its name to the matrix.
4. Run the command above with `--check` until it passes.

## Tools and why

Chosen in Task 6 (Dec 29, 2026) from the Task 7 tool comparison: reuse free,
permissively licensed tools and build only the glue.

- Sphinx-Needs 9.4 (MIT): requirements, hazards and limits as linked records.
- cargo-llvm-cov 0.9.4 (MIT/Apache-2.0): line coverage; branch and MC/DC
  coverage are not available on stable Rust.
- cargo-cyclonedx 0.5.10 (Apache-2.0): SBOM.
- GitHub artifact attestations: provenance of packs built on `main`.
- Not used: LOBSTER (AGPL-3.0) and OpenFastTrace (GPL-3.0), because the
  evidence tool may become a product; the Eclipse Trustable Software Framework
  is still incubating (v0.5.0, Sep 2026) and not on PyPI. Re-check it before
  changing the pack format: its statements map onto these records.
