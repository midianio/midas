# midas

The shared engineering standard for midian and every future midian project — the one answer to
*"how do we build this?"*, for humans and AI agents alike. `midas` is both the **repo** (the source of
truth) and the **binary** (the `midas` CLI that runs the release flow, checks projects against the
standard, syncs the agent docs, and scaffolds conventional pieces).

It is a **kit, not a cage**: opinionated defaults you inherit instead of rediscover, with recorded
escape hatches when a project genuinely needs to deviate. Everything here is **extracted from running
code** (the midian Rust backend + Svelte frontend, and the `midflow` release CLI), not invented.

## Start here

1. **[`SPEC.md`](./SPEC.md)** — what the standard is, its architecture, the `midas` CLI, the drift /
   versioning model, enforcement, and the rollout. *Read this first.*
2. **[`standards/`](./standards/)** — the conventions, by layer (+ the seed catalog with IDs/tiers).
3. **[`cli/README.md`](./cli/README.md)** — the `midas` binary build blueprint.

## What's in here

| Path | What |
| --- | --- |
| `SPEC.md` | The meta-spec — architecture, CLI, drift/versioning, enforcement, rollout, open decisions. |
| `standards/stack.md` | L1 — canonical tech choices + swap conditions. |
| `standards/backend/` | L2 — Rust/axum/sqlx conventions *(split-lift from midian's backend refs, Phase 0)*. |
| `standards/frontend/conventions.md` | L2 — SvelteKit / Svelte-5 / Capacitor conventions (authored, with refinements). |
| `standards/cli/conventions.md` | L2 — Rust CLI conventions (extracted by building `midas`). |
| `standards/process.md` | L4 — setup, CI, the midflow release flow, testing, migrations *(Phase 0)*. |
| `standards/agents.md` | L5 — the AI/agent playbook (delivery + the semantic-review contract). |
| `standards/playbooks/go-to-rust.md` | The reusable Go→Rust migration method *(prayer re-runs it; Phase 0)*. |
| `cli/` | The one-stop `midas` binary — built: `flow`/`check`/`drift`/`sync`/`doctor`/`touch`/`dev`/`migrate`/`agent`/`job`/`budget`/`task`/`context`/`stats` on its internal `core` contract kernel (`cli/src/core/`) *(blueprint in `cli/README.md`, live status in `BUILD.md`)*. |
| `templates/` | Runnable project skeletons embedded into the binary *(`rust-service` + `svelte-app` built & verified)*. |
| `packages/` | Home for **graduated** shared seams — empty for now; behavioral seams start vendored-with-provenance in each consumer *(→ Phase 3 to graduate)*. |
| `registry/` | Machine-readable convention catalog (`conventions.json`), embedded in the binary *(built; codemods later)*. |

## How a project consumes it

```sh
midas flow ship                 # release/branch flow: start·rebase·ship·tag·end·status·clean — shipped
midas flow start feat maps --worktree  # parallel instance in ../<project>-maps, own ports + maps.<project>.localhost — shipped
midas flow open mattrs/maps-1a2b  # same, for a branch that already exists locally or on origin  — shipped
midas flow instances            # list instances (ports, URL); `flow end maps` removes one        — shipped
midas check                     # mechanical lint vs the pinned standard; report drift     — shipped
                                #   (--changed = fast pre-commit pass; pair/structure checks
                                #    stay repo-wide. Review-tier conventions are delegated.)
midas drift                     # read-only briefing: what changes for this repo if the standard moves — shipped
                                #   (pinned→embedded outcome diff: blocking / action / ledger cleanup)
midas sync                      # refresh the version-stamped agent managed-block in this repo — shipped
midas explain BE-0010           # one convention, self-served: requirement, tier, escape, doc — shipped
midas conventions --tier check  # list the embedded catalog (filter by tier/escape/layer)  — shipped
midas deviate FE-0004 --reason "web-only"  # ledger a deviation without hand-editing TOML  — shipped
                                #   (--prune drops entries whose conventions now pass)
midas adopt                     # bring an EXISTING repo under the standard: manifest+docs+check — shipped
midas touch module billing        # scaffold a conventional piece — state/migration/component/module — shipped
midas touch project my-app --profile app  # scaffold a conformant project (midas.toml, agent docs, CI)   — shipped
midas agent run -p "fix the flaky parser test"  # route a prompt to the best agent CLI (claude·codex·grok·agy):
                                #   quota-aware, sandboxed by profile, safe fallback        — shipped
midas agent explain -p "…"      # which agent would get it and why (launches nothing)      — shipped
midas agent review --base main  # one independent read-only review of main...HEAD
git diff | midas agent council --skill code-review --stdin  # parallel review of unstaged edits
midas agent status              # installed agent CLIs, plans, quota windows               — shipped
midas agent config check        # validate midas.toml [agents] + midas.local.toml          — shipped
midas job start --goal "Explain how the parser handles empty values"  # read-only
midas job start ../brief.json --branch fix/parser  # local foreground job, stops for human review
midas job status --json         # inspect jobs across checkouts
midas task add "Check parser behavior" --swa SWA-123  # coordinate agent sub-work for a Swarm ticket
midas task ready --json         # list unblocked work without a live claim
midas context 1 --budget 1200   # preview the saved task using committed files
midas context SWA-123 --goal "Check parser behavior" --budget 2500 --json
midas job start --task 1        # include context by default, or pass --no-context
midas context J18f9a2b3c4d5e6f01a2b  # use the job ID from job status
midas stats --by agent,category --json  # this project’s human outcomes, costs, failed checks and drift
midas budget                    # plan windows, reservations and available headroom
midas job queue list            # pending local backfill
midas upgrade                   # carry the project to a newer standard version via codemods — deferred
```

Claude uses `--permission-mode auto` for `workspace-write`. Claude and Codex default to premium
with a 15% reserve. See the [agent profiles](cli/README.md#agent-permission-profiles) and
[read-only council and review guide](cli/README.md#read-only-councils-and-reviews).
Every local task requires an offline Swarm ticket ID, including tasks added from JSON.
The [task guide](cli/README.md#local-tasks-and-claims) covers dependencies and leased claims.
The [job guide](cli/README.md#durable-local-jobs) covers verification, acceptance and 30-day
cleanup of unreferenced decisions and cached symbols. Resumable jobs and pending reviews stay available.
[Context and outcome learning](cli/README.md#context-and-outcome-learning) explains the offline
brief, token estimate and how the last 30 days of this project’s decisions affect routing.
Linked worktrees share learning. `agent explain` names the project used.

Each project carries a `midas.toml` lockfile pinning its `midas` version (which governs the CLI, the
embedded rules, **and** the shared-package versions — one git tag), declaring per-layer stack state,
and ledgering intentional deviations. See `SPEC.md §5` (CLI), `§7` (drift/versioning), `§8`
(enforcement).

## Status

v1 (2026-06-25). Architecture resolved via a full design grill (see `SPEC.md`). **Phase 0 (extract)
docs complete:** the spec; stack; backend (+ the Go→Rust playbook); frontend; CLI; process; and agent
conventions; the CLI build blueprint; and the seed catalog (≈60 IDs with enforcement tiers).
**Built (Phase 1–2):** a Cargo workspace producing the one-stop `midas` binary on its internal `core`
contract kernel (`cli/src/core/`) — `midas flow` (ported midflow), mechanical `midas check` (reads the embedded
`registry/conventions.json`; `banned-call` + `file-structure` kinds; gates CI at exit `2`),
`midas sync`, `midas doctor`, and `midas touch` (deterministic `state`/`migration`/`component`/`module`
scaffolding — `module` writes the 4-file backend skeleton + wires `pub mod`). The repo dogfoods its
own `midas.toml` and `midas check` runs clean on it. `midas touch project <name>` scaffolds a whole conformant
project (manifest + agent docs + CI + dir shape) — and lays down **runnable, conformant skeletons**:
`rust-service` (axum, `--profile service`) and `svelte-app` (SvelteKit/Svelte 5 runes, `--profile
app`), each verified to pass `midas check` and build (cargo / bun). The delegated semantic review is
turnkey via [`standards/review-agent-prompt.md`](./standards/review-agent-prompt.md). **Deferred:**
`midas upgrade` /
codemods; the in-binary semantic adapter (inverted — `midas check` is mechanical-only; the team's
review agent invokes `midas check --json` + reads `standards/`); shared-package workspaces
(vendor-with-provenance is the default — nothing is shared up front, not even the CLI kernel). Nothing is enforced in a project until the
conventions are real and both midian and prayer pass `midas check` — see `SPEC.md §10` and `BUILD.md`.
