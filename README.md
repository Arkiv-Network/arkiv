# Arkiv harness

![rust-docker-build status](https://github.com/Arkiv-Network/arkiv/actions/workflows/rust.yml/badge.svg)
![python-lint status](https://github.com/Arkiv-Network/arkiv/actions/workflows/lint.yml/badge.svg)

Black-box test harness for the Arkiv database-chain. Stands up a devnet with kurtosis and drives it from the outside.

The Execution Layer is a dummy `arkiv-reth` (vanilla reth for now).

## Layout

```
arkiv/
├── bin/
│   ├── arkiv-reth/                     # dummy EL — vanilla reth wrapper
│   └── arkiv-cli/                      # black-box driver (skeleton)
│
├── crates/
│   ├── arkiv-bindings                  # Encoding helpers (entities, operations, attributes)
│   ├── arkiv-genesis                   # Genesis Chain Initialization params
│   ├── arkiv-harness                   # node client with shared config types
│   ├── arkiv-interfaces
│   ├── arkiv-query                     # Parser for Arkiv DB query language
│   ├── arkiv-reth-chainspec            # reth ChainSpec + the Arkiv minimum-base-fee rule, and the --chain parser
│   ├── arkiv-reth-executor             # Main EVM integration with modifications (e.g: smart contracts not supported)
│   ├── arkiv-reth-mpt-committed-store  # Implement storage
│   ├── arkiv-reth-rpc                  # available JSON RPC endpoints (read-only)
│   ├── arkiv-reth-statemanager
│   └── arkiv-rpc-types                 # Shared request and response types for the JSON-RPC API
│
├── docker/                             # Dockerfiles for debian-slim
│   ├── arkiv-reth-dev.Dockerfile
│   └── arkiv-reth.Dockerfile
│
├── kurtosis/
│   ├── arkiv-chain.yaml                # ethereum-package args
│   └── integration/                    # bun + Arkiv SDK tests against the running enclave
│
├── scripts/
│   └── kurtosis/                       # up / down helpers
│       ├── check.py
│       ├── down.py
│       └── up.py
```



## Usage

> **Prerequisites:**
>
> - [Rust](https://rust-lang.org/tools/install/) installed
> - [just](https://just.systems/man/en/packages.html) 1.46 or newer, the command runner
> - [Docker](https://www.docker.com/)
> - [Kurtosis](https://docs.kurtosis.com/install)  CLI

Every task is a [just](https://just.systems) recipe; `just` on its own lists
them all.

```sh
just build                     # build the workspace
just test                      # nextest, then the doc tests
just check_code                # rustfmt check + clippy, as CI gates them
just deny                      # cargo-deny: dependency licenses, bans, sources
just kurtosis_up               # build arkiv-reth image, run devnet
just kurtosis_up_prebuilt      # the same, on the binary `just build` made
just kurtosis_down             # tear down
```

The recipes build with cargo's default profile. Set `PROFILE` to change it,
as CI does: `PROFILE=dev-fast just build`, or `just profile=dev-fast build`.

`just kurtosis_up` builds the `arkiv-reth` image and brings up a two-node Arkiv-only
network in one enclave via `ethereum-package`: one Lighthouse participant with
one validator (the sequencer) and one with zero validators (the follower).
There is no L1/L2 or settlement-chain coordination.

Scaffold only — the workspace builds and the devnet is wired; real harness logic comes next.

## Development

CI workflows include:

- `[rust.yml](./.github/workflows/rust.yml)`: 🦀 Rust checks and 🐳 Docker publishing for
`arkiv-reth` and `arkiv-reth-dev`.
- `[lint.yml](./.github/workflows/lint.yml)`: 🐍 Linting and formatting with [Black]((https://black.readthedocs.io)) over the Python scripts, using configs from `[pyproject.toml](./pyproject.toml)`.
- `[kurtosis.yml](./.github/workflows/kurtosis.yml)`: 🧪 the two-node sequencer/follower smoke test, followed by the SDK integration tests in `kurtosis/integration`.
- `[dependencies.yml](./.github/workflows/dependencies.yml)`: 📦 `just deny`
([cargo-deny](https://github.com/EmbarkStudios/cargo-deny)) over dependency licenses, bans and sources, when dependencies change.

The workflows run the same `just` recipes you run locally, so a green
`just check_code`, `just test` and `just deny` mean the same as CI's checks. Only the CI
plumbing — runner setup, the shared build caches, artifacts and image
publishing — lives in the workflow files.

Enable the local pre-commit hook with `pip install pre-commit && pre-commit install` — black then runs on staged Python before each commit.

### Dev container (optional)

`.devcontainer/` holds a light container with the pinned Rust toolchain and the
system packages the workspace build needs. Open the repo in VS Code and choose
**Reopen in Container**; native setups are unaffected. Build output and the
cargo caches live on named Docker volumes, so rebuilding the container keeps
them. The container has no Docker access, so Kurtosis runs stay on the host.

```sh
# Run the arkiv-interfaces unit tests
just nextest -p arkiv-interfaces
```

## Releasing

Every merged commit on `main` is pushed to GHCR automatically as
`ghcr.io/arkiv-network/arkiv-reth` and `ghcr.io/arkiv-network/arkiv-reth-dev`,
tagged `sha-<short-commit>` and `latest`. Every tag is a manifest list covering
`linux/amd64` and `linux/arm64`. To cut a versioned release, tag a commit with
`vX.Y.Z` — the same images get pushed with that version tag.

**CLI** — tag the tip of main and push the tag:

```sh
git checkout main && git pull
git tag v0.2.0
git push origin v0.2.0
```

**GitHub UI** — [Releases](https://github.com/Arkiv-Network/arkiv/releases) → *Draft a new release* → *Choose a tag* → type the new `vX.Y.Z` and pick *Create new tag on publish* (target: `main`) → *Publish release*.

Either way, the build shows up under [Actions → rust](https://github.com/Arkiv-Network/arkiv/actions/workflows/rust.yml); images appear on GHCR when the `docker` job finishes (~1 h, cold build).

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE) or
  <http://www.apache.org/licenses/LICENSE-2.0>)
- MIT license ([LICENSE-MIT](LICENSE-MIT) or <http://opensource.org/licenses/MIT>)

at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in the work by you, as defined in the Apache-2.0 license, shall be
dual licensed as above, without any additional terms or conditions.
