# Enumeray 2 · public workspace

Enumeray is designed to let an author share a program from a trusted host and
a recipient run it using prepared inputs. Both parties connect outbound.

**M0 development build.** The binary supports `--help` and `--version`.
Sharing, submission and collection are planned. Examples run as standalone
programs. Use `v1-final` for the first-generation source and matching manuals.

## Start here

- Read the [specification](spec/README.md), [feature catalogue](spec/FEATURES.md)
  and [acceptance criteria](spec/verification/acceptance.md).
- Explore the [meter project and seven other examples](spec/examples/README.md).
- Build with the [pinned Rust toolchain](rust-toolchain.toml).

```sh
cargo build --locked
cargo run --locked -- --help
cargo run --locked -- --version
```

See [CONTRIBUTING.md](CONTRIBUTING.md) for the full check and
[AGENTS.md](AGENTS.md) for repository instructions. Public code is distributed
under the [Apache License 2.0](LICENSE).
