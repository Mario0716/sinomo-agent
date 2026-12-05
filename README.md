<div align="center">

<img src="crates/sinomo-app/assets/logo.svg" width="128" alt="Sinomo Agent logo">

# Sinomo Agent

**A local-first, distributed runtime for continuously operating AI systems.**

One runtime that spans your own devices. A single machine is a complete
cluster, and every device you add extends it.

[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](#license)
[![Rust 1.95+](https://img.shields.io/badge/rust-1.95%2B-orange.svg)](docs/user/getting-started.md#1-check-the-requirements)
[![Status: pre-1.0](https://img.shields.io/badge/status-pre--1.0-yellow.svg)](#project-status)
[![Platforms: Windows | Linux](https://img.shields.io/badge/platforms-Windows%20%7C%20Linux-lightgrey.svg)](docs/user/getting-started.md)

[Getting started](docs/user/getting-started.md) ·
[Documentation](docs/README.md) ·
[System overview](docs/system-overview.md) ·
[Architecture](docs/architecture.md) ·
[Contributing](CONTRIBUTING.md)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/readme/app-chat-dark.png">
  <img src="docs/assets/readme/app-chat-light.png" width="860" alt="The Sinomo Agent desktop app showing an agent conversation">
</picture>

</div>

## What Is Sinomo Agent?

Sinomo Agent is a local-first, distributed runtime for continuously operating AI
systems. It runs agents, models, durable memory, tools, shared files,
perception, devices, and controlled software updates as one system across the
machines you own.

A single machine is a complete one-node Sinomo cluster. Additional trusted
devices extend the same runtime while keeping data placement, device ownership,
privacy, availability, and final effect authority explicit.

Sinomo Agent is the runtime around model providers; it is not itself a hosted model
service or a general-purpose distributed database.

## One Runtime Across Your Devices

```mermaid
flowchart LR
    subgraph cluster["One Sinomo cluster"]
        direction LR
        workstation["Workstation<br/>Sinomo node"]
        server["Home server<br/>Sinomo node"]
        laptop["Laptop<br/>Sinomo node"]
        workstation <--> server
        server <--> laptop
        workstation <--> laptop
    end

    shared["Shared by every node<br/>identity · cluster KV · routing · services · DFS/SIFS · policy · rollout"]

    cluster --- shared
```

Adding a server, phone, workstation, or sensor extends the same cluster; it
does not move the installation into a separate centralized mode.

| | |
|---|---|
| **Cluster control plane** | Explicit local versus authoritative cluster state backed by reactive Raft. |
| **Networking** | Routed typed object RPC, service discovery, and direct or relayed transports. |
| **SIFS shared files** | A shared versioned filesystem with per-object placement policy. |
| **Durable agents** | Durable model-backed agents with tools, skills, sessions, cancellation, steering, context assembly, and compaction. |
| **Inspectable memory** | Indexed-file memory with inspectable source evidence and rebuildable indexes. |
| **Rollout and recovery** | Sandbox, module, build, evaluation, rollout, activation, and recovery paths. |
| **Node-local policy** | Policy and permission boundaries for host, device, and remote effects. |
| **Observability** | Structured operational events, logs, metrics, traces, profiling, integration harnesses, and executable Quint specifications. |
| **Three surfaces** | A CLI, terminal interface, and graphical app over the same local runtime. |

<table>
  <tr>
    <td width="50%"><img src="docs/assets/readme/app-cluster-dark.png" alt="The Cluster topology view showing three nodes on one LAN"></td>
    <td width="50%"><img src="docs/assets/readme/app-files-dark.png" alt="The Files view listing a SIFS folder with replica counts per entry"></td>
  </tr>
  <tr>
    <td align="center"><sub>Cluster topology across your devices</sub></td>
    <td align="center"><sub>Shared files with per-object placement</sub></td>
  </tr>
</table>

## Architecture

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/readme/architecture-dark.svg">
  <img src="docs/assets/readme/architecture-light.svg" alt="Sinomo Agent architecture: R0 foundation, R1 trusted runtime, R2 services, and applications, each with its key crates grouped by function">
</picture>

The workspace is layered into rings. R0 is the distributed foundation every
node shares, R1 is the trusted runtime on each node, R2 holds the agent
services, and the applications sit on top. Lower rings never depend on higher
ones, and the build enforces that direction.

A request can be served by a local or a remote service. Discovery never grants
trust, model output never grants tool authority, and building an artifact never
grants activation authority. The node that owns a device, secret, file, or host
capability performs the final check.

Read the [system overview](docs/system-overview.md) for the complete mental
model and [architecture](docs/architecture.md) for normative boundaries.

## Quick Start from Source

The workspace requires Rust 1.95 or newer and Git. The cross-platform CLI does
not require the graphical application's desktop libraries.

Sinomo Agent stores local state under `~/.sinomo` by default. To create a separate
persistent installation, choose and export `SINOMO_DATA_DIR` before installing.

**1. Build, package, and install** from a clean committed checkout at the
repository root:

```sh
export SINOMO_DATA_DIR="$HOME/.sinomo-dev"   # optional

TARGET=x86_64-unknown-linux-gnu
cargo build --locked -p sinomo --target "$TARGET"
cargo run --locked -p sinomo-installer --bin sinomo-package -- \
  . "target/$TARGET/debug" "target/$TARGET/debug" "$TARGET" dev
"target/$TARGET/debug/sinomo" install --add-to-path
```

<details>
<summary>Windows (PowerShell)</summary>

```powershell
$env:SINOMO_DATA_DIR = "$HOME\.sinomo-dev"   # optional

$Target = "x86_64-pc-windows-msvc"
cargo build --locked -p sinomo --target $Target
cargo run --locked -p sinomo-installer --bin sinomo-package -- . "target\$Target\debug" "target\$Target\debug" $Target dev
& "target\$Target\debug\sinomo.exe" install --add-to-path
```

</details>

> [!IMPORTANT]
> `install` registers per-user daemon startup and starts the main and shadow
> daemons. An existing installation is verified instead of overwritten. Check
> the selected data directory before running it.

**2. Create the one-node cluster.** Start a new shell so `sinomo` is on `PATH`:

```sh
sinomo cluster init --name workstation
sinomo cluster health
```

Run `cluster init` only for a new data directory. An existing installation
should start with `sinomo cluster status` instead.

**3. Connect a model provider**, choose one of its available models, then open
the terminal interface:

```sh
PROVIDER=your-provider-id
MODEL=your-model-id
sinomo providers auth "$PROVIDER"
sinomo providers test "$PROVIDER"
sinomo models list --provider "$PROVIDER"
sinomo models default --provider "$PROVIDER" --model "$MODEL"
sinomo
```

`sinomo models help` lists the provider IDs. Local Ollama and LM Studio
runtimes can run without credentials.

The complete [getting-started guide](docs/user/getting-started.md) explains
the graphical installer, daemon lifecycle, provider choices, the graphical app,
health checks, and safe next steps.

## Documentation

| Audience | Start here |
|---|---|
| Users and operators | [User guide](docs/user/README.md) |
| Developers | [Developer guide](docs/developer/README.md), including research and evaluation workflows |
| Potential contributors | [Contributing](CONTRIBUTING.md) |
| Everyone | [Documentation index](docs/README.md) and [glossary](docs/glossary.md) |

Subsystem architecture, exact formats, formal verification, active plans, and
literature notes are indexed in [docs/README.md](docs/README.md).

## Project Status

> [!NOTE]
> Sinomo Agent is an active pre-1.0 system. Interfaces can change between versions.

| Area | State |
|---|---|
| Cluster, network, KV/Raft, storage, DFS/SIFS, daemon, module, sandbox, and rollout foundations | Implemented; the overall architecture is stable enough to document as a system |
| Agent, memory, multimodal, placement, evaluation, and self-evolution behavior | Continues to evolve |

## Repository Layout

| Path | Purpose |
|---|---|
| `crates/` | R0 foundation, R1 trusted runtime, R2 services, and applications |
| `modules/` | Native extension modules and opt-in benchmark adapters |
| `docs/` | Audience guides, architecture, references, plans, evaluation guidance, and research notes |
| `specs/quint/` | Executable protocol models, contracts, checks, and scenarios |
| `docker/` | Container images and multi-node validation harnesses |
| `lints/` | Dylint architecture lints, including the DFS/KV access boundary |
| `distribution/` | Distribution profile that enumerates the default external modules |
| `scripts/` | CI, formal, debugging, and platform helpers |
| `skills/`, `.agents/skills/` | Contributor workflow skills for performance analysis, components, protocols, Docker verification, and rollout |

Every crate declares a trust ring in its manifest. The workspace boundary test
enforces dependency direction and the separation between networking, KV, and
the cluster bridge. See [workspace and trust rings](docs/developer/workspace-and-trust-rings.md).

## Contributing

Sinomo Agent welcomes focused fixes, documentation, tests, formal models, benchmarks,
new adapters, and carefully scoped subsystem improvements. Start with
[CONTRIBUTING.md](CONTRIBUTING.md), and read the owning architecture document
before a cross-crate change.

Questions and bug reports are welcome in
[GitHub issues](https://github.com/sinomo-lab/sinomo-agent/issues).

## License

Licensed under either of the [MIT license](LICENSE-MIT) or the
[Apache License, Version 2.0](LICENSE-APACHE), at your option.
