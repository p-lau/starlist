# Versioning

starlist follows [Semantic Versioning](https://semver.org/) from 1.0.0. Agents, scripts and dashboards depend on its interface, so this page says what that interface is and how it may change.

## What is stable

From 1.0.0, within a major version:

- **MCP tools** ([tools.md](tools.md)): no tool is removed or renamed, no argument is removed, renamed or made required, and no output field is removed, renamed or changes type. Enum values (`kind`, `verdict`, `state`) aren't removed or renamed.
- **JSON API** ([api.md](api.md)): `/api/v1` follows the same rules. A breaking change gets a new prefix (`/api/v2`), and the old one stays for at least one minor release.
- **Command line and `starlist.toml`**: commands, flags and environment variables aren't removed or renamed, and their defaults don't change in a way that loses data or opens access.
- **The database**: a newer release opens and upgrades an older database. Going back to an older release after an upgrade isn't supported.
- **Pattern IDs**: the same line gets the same pattern ID, so IDs an agent or a ticket holds keep working. Masking improvements that would change IDs wait for a major version.
- **Hub pushes**: the push protocol only changes in a major version, so collectors and a hub of the same major version work together, in any order of upgrade.

## What may change in a minor release

- New tools, arguments, output fields, enum values, API endpoints, flags and log sources. Clients should ignore fields they don't know.
- Tool descriptions and the MCP instructions, which are written for agents and get tuned.
- Wording inside text fields (`why`, `note`, `template` masking of new formats), ranking and thresholds of findings, and answer sizes within the documented limits.
- What redaction catches: it only ever catches more.
- What the prompt-injection guard flags and defangs: the markers are heuristics and get tuned, so more or fewer phrases may be caught in a minor release. The `[untrusted: ...]` format and the `injection_suspected` field are stable.
- The dashboard, which isn't an interface.

## starlist-core

The `starlist-core` crate is versioned with the binary. Its public Rust API follows the usual Cargo rules: a breaking change to it is a major version.

## starlist-ci

`starlist-ci` is versioned with the binary too. Its interface is its options, the JSON output fields (`summary`, `events`, `patterns`, `findings` and the fields of each finding, `remaining`, `trimmed`) and the action's inputs and outputs, with the same rules as above. The Markdown report's layout, and the wording, ranking and thresholds of findings, may change in any release.

## The starlist crate's Rust API

The `starlist` crate also builds a library, so its tests, examples and binaries can share code. That library isn't an interface: its modules may change in any release, and the crate's version follows the binary's interface above, not the library's. Depend on `starlist-core` for the log engine.

## Minimum Rust version

The minimum supported Rust version is the `rust-version` in Cargo.toml, and CI builds with it. Raising it is allowed in a minor release and is noted in the changelog.

## Before 1.0.0

0.x releases may change anything, and say so in [CHANGELOG.md](../CHANGELOG.md).

## Checking it

`tests/interface.rs` starts a server, calls every tool and compares the tool names, arguments and output fields with [tools.md](tools.md). A pull request that changes them updates that file (`UPDATE_INTERFACE=1 cargo test --test interface`) and notes the change in the changelog, so a removal can't slip in unnoticed.
