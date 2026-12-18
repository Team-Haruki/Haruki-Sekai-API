# CI and release build ownership

## Investigation (2026-09-30)

The Actions API reported 133 caches totaling 11.32 GiB: about 6.87 GiB of
BuildKit cache and 4.45 GiB of Rust cache. Much of this was stored under PR
merge refs and individual tag refs. Active uploaded artifacts were another
1.03 GiB (259 artifacts). These are separate storage categories.

For v6.27.0, the Docker build log showed dependency recompilation in the
single `RUN cargo build --release --locked` layer taking 10m58s. The same
source was built for the PR, main push, and tag push. Sonar had no compiled
coverage cache. Native release caches were written under isolated tag refs,
while the main branch never prepared native release binaries.

## Responsibilities (since 2026-10-01: shared templates)

`ci.yml` and `release.yml` call the reusable workflows in
[seiunx-dev/ci-templates](https://github.com/seiunx-dev/ci-templates) at `@v1`.
`docker.yml` and `sonar.yml` were folded into `ci.yml`.

| Workflow / job | PR | main | Version tag |
| --- | --- | --- | --- |
| CI / Rust | fmt + Clippy (every workspace member, and `tools/schemagen`); tests once under cargo-llvm-cov with Postgres, incl. the ignored `ingest::tests postgres` tests; MSRV 1.94 `cargo check` | Same; saves the Rust caches | — |
| CI / Python tools | unittest + coverage | Same | — |
| CI / Schema drift | Runs `tools/schemagen` on a pinned toolchain (its `rust-version`, `RUSTUP_TOOLCHAIN` in the job) and fails when `schema_info.json`, `ent_schemas/generated/` or `docs/migrations/master_tables.sql` change ([schema.md](schema.md)) | Same | — |
| CI / Sonar | Scans the uploaded coverage (no second test run) | Same | — |
| CI / Docker | Build only, when Docker inputs change; reads the registry cache | Runs in parallel with the tests; pushes `:sha-<sha>`, `:sha-<sha7>` as soon as the build finishes; writes the registry cache | — |
| CI / CI OK | Single required check | Same | — |
| CI / Docker tags | — | After `CI OK`: moves `:main` to the digest the Docker job pushed (`docker-retag.yml`, no rebuild) | — |
| Release | — | — | Gate (tag == `v` + Cargo version, waits for `CI OK`), build linux/macos/windows archives, re-tag `:sha-<sha>` as `:X.Y.Z`/`:X.Y`/`:latest`, publish the GitHub Release |
| Release, pre-release tag (`v7.0.0-<commit>`, `v7.1.0-rc.1`) | — | — | Gate (version from the tag, waits for `CI OK`) + `Pre-release tag` job (tag == `v` + Cargo version, or `v` + Cargo version + `-` + the first 7+ characters of the tagged commit), archives, re-tag `:sha-<sha>` as `:<tag version>` only (no `:X.Y`, no `:latest`), publish a GitHub **pre-release** that is never marked latest |

A manual `Release` dispatch is a dry run: gate + archives only, nothing is
published.

A test build of a release is the pre-release tag `v<Cargo version>-<sha7>` on the
very commit that later gets `v<Cargo version>`: both promote the same `:sha-<sha>`
image, so the formal release ships the bytes that were verified
([release-7.0.0.md](release-7.0.0.md)). The shared `release-gate.yml` can only
require tag == `v` + manifest version, so `release.yml` switches the gate to
`version-source: none` for tags with a `-` and checks them in its own
`Pre-release tag` job; formal tags and dry runs are unchanged. Docker
(`latest: auto`, `docker/metadata-action` semver rules) and the GitHub Release
(`prerelease` from the gate) already treat a version with a `-` as a pre-release. Asset names are unchanged (`haruki-sekai-api-<label>.tar.gz|zip`,
flat layout, plus `SHA256SUMS-<tag>.txt`). Main images carry
`org.opencontainers.image.version=main-<sha7>`; promoted release tags reuse
that image unchanged. `:main` lags the `:sha-*` tags until `CI OK` passes, so it
never points at a commit that failed CI.

Docker uses cargo-chef 0.1.78 with the same Rust base for planning and building.
Its recipe isolates dependency compilation (including masking local package
versions) from application source changes. Only Cargo inputs, `src`,
`crates` (the workspace's leaf crates), the schema and committed structures
enter the build context. Registry cache
`ghcr.io/team-haruki/haruki-sekai-api:buildcache` replaces the per-ref GHA
BuildKit cache; only main writes it. PRs and tags do not save large Rust caches.
Coverage is produced by the single CI test run and handed to Sonar as an artifact.

Native archives contain the API, registry, ingester, standalone ingest command,
egress relay, `schema_info.json` and `Data/structures` (the Nuverse schema
assets, at the same relative path as in the image). Benchmark executables are not release targets. Release
archive artifacts are kept for one day and Docker build records for three; published GitHub
Release assets are independent of that temporary retention.

The first build must populate the new caches. Subsequent build times must be
measured on Actions; dependency-layer reuse and tag promotion eliminate work,
but cold-build speed is not promised. Existing caches/artifacts are not removed
by these workflows; obsolete GHA BuildKit caches can be reclaimed after the
new main registry cache is verified.

References: [cargo-chef](https://github.com/LukeMathWalker/cargo-chef),
[Rust cache](https://github.com/Swatinem/rust-cache),
[LLVM coverage](https://github.com/taiki-e/cargo-llvm-cov).
