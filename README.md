# Loom

> Describe an artifact once, materialize exactly the files you need anywhere as
> ordinary independent files, and deduplicate bytes across versions and
> projects.

Loom is a portable, daemonless, content-addressable artifact store in Rust built
around FastCDC v2020 chunking, per-directory Merkle trees, and safe CoW /
streaming materialization.

## Planning & Architecture

This repository uses staged **RFC Flow** (`rfc-flow`):

- **Product Constitution:** [`docs/axioms.toml`](docs/axioms.toml)
- **RFC Map & Current Epic:** [`docs/rfcs/README.md`](docs/rfcs/README.md)
- **Generated RFC Index:** [`docs/rfcs/INDEX.md`](docs/rfcs/INDEX.md)
- **Subsystem Canon (present-tense reference as RFCs ship):** [`docs/canon/README.md`](docs/canon/README.md)
- **Initial Architecture Review & Background:** [`docs/per/0000-initial-architecture-review/revised-loom-plan.md`](docs/per/0000-initial-architecture-review/revised-loom-plan.md)

Quick checks:

```sh
rfc-flow status
rfc-flow check
rfc-flow axiom list
```
