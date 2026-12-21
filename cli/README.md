# `midas` CLI — build blueprint

The implementation sketch for the `midas` binary. Design rules: `SPEC.md §5` (surface), `§7` (drift /
embed / manifest), `§8` (enforcement). Conventions it must itself obey: `standards/cli/conventions.md`.
This was the build blueprint; the core (`flow` / `check` / `sync` / `doctor` on the internal `core`
contract kernel) is now built — see `BUILD.md` for live status. Deferred surfaces (`upgrade` / codemods,
scaffolding, the semantic pass) remain indicative.

## Crate layout

```
midas/
├── Cargo.toml                # workspace (one member: cli)
├── registry/history/         # frozen per-version snapshots (drift's offline diff base)
├── cli/                      # the one-stop `midas` binary
│   ├── Cargo.toml            # [[bin]] name = "midas"
│   └── src/
│       ├── main.rs           # clap derive root; dispatch; map Outcome/Error → exit code
│       ├── manifest.rs       # typed midas.toml loader
│       ├── registry.rs       # embedded conventions.json model
│       ├── core/             # the CLI contract kernel — built
│       │   └── {global,output,exit,confirm,prompt,config,style,log}.rs + mod.rs
│       ├── agent/            # routing, adapters, process groups, council skills and reports
│       ├── flow/             # ported midflow → midas flow (git, gh, pscale, env, config)
│       ├── checks/           # mechanical check kinds (banned-call, file-structure, banned-file, managed-block)
│       └── cmd/{flow,agent,job,check,drift,sync,doctor,add,new,dev,migrate,touch,templates}.rs   # shipped · upgrade/gen deferred
└── registry/                 # conventions.json (embedded at build); codemods later
```

`midas` builds every command on its internal `core` kernel for everything in `standards/cli` (global
flags, `Output` writer, exit-code mapping, `confirm`, config loader, tty/color, tracing). So the
agent-runnable contract is enforced once, centrally, not re-implemented per command.

## Global flags (from the `core` kernel)

`--json` · `--yes` · `--quiet` · `--verbose` · `--no-color`. Every subcommand inherits them.

## Command surface

| Command | Key flags | stdout (`--json`) | Exit | Status |
| --- | --- | --- | --- | --- |
| `midas flow <verb>` | start·open·rebase·ship·tag·end·status·clean·instances·env pull; `start --worktree [--path]`, `open <branch> [--name] [--path]`, `end <name> [--delete-data]` | per-subcommand (`start --worktree` and `open` add `worktree{name,slot,path,host,envPulled}`) | 0 / 1 / 2 / 3 | **shipped** |
| `midas check` | `--changed`, `--base` | `{version, root, mechanical:{…}, semantic:{delegated,…}}` | 0 / 2 / 3 | **shipped** (mechanical) |
| `midas sync` | `--check` | files touched + block version | 0 / 2 | **shipped** |
| `midas doctor` | — | env diagnosis | 0 / 2 | **shipped** |
| `midas touch state\|migration\|component\|module <name>` | `--dir`, `--ui`, `--no-wire`, `--force` | stamped file paths (+ `pub mod` wiring for `module`) | 0 / 2 / 3 | **shipped** |
| `midas touch handler\|pane …` | kind-specific | stamped file paths | 0 / 3 | next |
| `midas touch project <name>` | `--profile`, `--dir`, `--force` | created project file list | 0 / 2 / 3 | **shipped** (incl. `rust-service` + `svelte-app` skeletons) |
| `midas dev [names…]` | `--no-watch`, `--kill-ports`, `--idle-seconds N`, `--pin`, `--job ID`, [pin and unpin](#preview-lifetime) | streamed prefixed process output | 0 / 1 / 3 | **shipped** (concurrent runner + pscale tunnel; auto-migrate when isolated; `[dev]` in midas.toml; in a linked worktree runs as that instance on shifted ports with `[dev.env]` rendered; teardown on Ctrl-C/SIGTERM/SIGHUP) |
| `midas proxy` | `--port` (default 80, or `MIDAS_PROXY_PORT`) | logs only | 0 / 1 | **shipped** (routes `<name>.<project>.localhost` to each running instance; `midas dev` starts it when `[dev] proxy` is set) |
| `midas migrate [apply\|status]` | `--force` on apply | `{newly_applied, states[]}` | 0 / 1 / 2 / 3 | **shipped** (forward-only runner over the local tunnel; apply requires isolation unless `--force`; OPS-0008/0009) |
| `midas agent run -p <prompt>` | `--stdin`, `--agent`, `--model`, `--effort`, `--strategy`, `--exclude`, `--second-opinion`, `--permission read-only\|workspace-write\|full`, `--no-fallback`, `--timeout`, `--allow-nested` | `{agent, model, permission, exit_code, output, attempts[], tree_changed, read_only_violation}` | 0 / 1 / 2 / 3 | **shipped** (routes across claude·codex·grok·agy on task fit + quota; permission profile enforced by each CLI's own flags; fallback only on a real rate-limit/auth signal with an unchanged work tree; process-group kill on timeout) |
| `midas agent council [question]` | `--lenses`, `--skill`, `--stdin`, `--synthesizer`, `--no-synthesis`, `--dry-run` | [council report](#read-only-councils-and-reviews) | 0 / 1 / 2 / 3 / 130 | **built** |
| `midas agent review` | `--base`, `--focus`, `--dry-run` | same report with `review{base, base_sha, head_sha, dirty}` | 0 / 1 / 2 / 3 / 130 | **built** |
| `midas agent explain -p <prompt>` | same routing flags | `{selected, model, fallback_order, classification, ranking[], outcome_project, command, policy_source}` | 0 / 2 / 3 | **shipped** (launches nothing) |
| `midas agent status` | `--refresh` | `{agents[]{installed, enabled, plan, windows[], stale…}}` | 0 / 1 / 3 / 130 | **shipped** (130 on interrupted refresh) |
| `midas agent config check` | — | `{ok, errors[], warnings[], shared, local, detection, agents, effective}` | 0 / 2 | **shipped** (fail-closed validation of `midas.toml [agents]` and `midas.local.toml`) |
| `midas budget` | `--json` | [plans and windows](#subscription-budget-and-backfill) | 0 / 1 / 2 / 3 | **built** |
| `midas job queue <verb>` | add · list · remove · run-due | [queue entries, deferral or job](#subscription-budget-and-backfill) | 0 / 1 / 2 / 3 / 130 | **built** |
| `midas task <verb>` | add · link · unlinked · ready · show · block-on · unblock · remove · claim · heartbeat · release · close | [task or ready list](#local-tasks-and-claims) | 0 / 1 / 2 / 3 | **built** |
| `midas job <verb>` | start · status · logs · report · resume · cancel · accept | [job manifest, list or log](#durable-local-jobs) | 0 / 1 / 2 / 3 / 130 | **built** |
| `midas context <id>` | `--budget N`, `--goal TEXT` and repeatable `--allow GLOB` for SWA | [bounded brief](#context-and-outcome-learning) | 0 / 1 / 2 / 3 | **built** |
| `midas stats` | `--by agent,category` | [project outcomes and costs](#context-and-outcome-learning) | 0 / 1 / 2 / 3 | **built** |
| `midas setup` / `teardown` | `--no-db` / `--yes` | bootstrapped / torn down | 0 / 1 | later |
| `midas gen types` | `--out` | written path | 0 / 1 | deferred |
| `midas upgrade` | `--to <ver>`, `--dry-run` | applied codemods + residuals | 0 / 1 | deferred |

Exit codes per `CLI-0004`: `0` ok · `1` tool error · `2` expected-negative (drift/dirty/no) · `3`
usage · `4` advisory · `130` interrupted. An interrupted child of `midas agent run` has
`exit_code: 130` in the report. The command itself exits `2` when the final attempt fails.

**`midas check` is mechanical-only** (`0`/`2`/`3`, `1` on tool error) and owns the CI gate at
exit `2`. The semantic / review-tier arm is **delegated to an external review agent,
out-of-process**, so it can't block the gate; `[check] semantic_strict` is surfaced in `--json` for
that agent / CI to escalate on its own.

## `midas.toml` (the lockfile) — full schema

```toml
[standard]
version = "0.4.1"          # pins midas (binary + embedded rules + package versions); = a git tag
profile = "app"            # service | app | cli | library | pipeline

[stack]                    # per-layer current/target; a layer is checked vs its CURRENT stack
backend  = { current = "go", target = "rust" }
frontend = { current = "svelte" }

[layout]                   # where each layer lives; the registry's check globs are layer-relative
backend  = "app/api"       # (these are the defaults — omit unless the repo's shape differs)
frontend = "app/web"

[check]
semantic_strict = false    # opt-in; surfaced in --json for the external review agent / CI to gate on
                           # (midas check itself never blocks on semantic concerns)
[check.allow]              # per-project allow-list: convention id → extra allow_in globs
"BE-0016" = ["app/api/src/modules/sharelink/service.rs"]

[flow]                     # ported-midflow config (was hardcoded in midflow); defaults reproduce it
trunk         = "dev"      # midflow MainBranch (this repo overrides to "main")
promotion_bases = ["main"] # optional; PRs targeting these are promotions, not wrong-base
# overlap_drafts = true    # include draft PRs in ship overlap warnings
pscale_org    = "midian"
pscale_db     = "application"
pscale_parent = "dev"
pscale_region = "us-east"
tunnel_port   = 3309
# api_env_local / env_marker — overridable per repo (env_marker defaults to "midas")

[agents.permissions]       # `midas agent` — shared policy, read from the BASE branch (origin/<trunk>)
default = "workspace-write" # read-only | workspace-write | full
max     = "workspace-write" # the ceiling; a branch cannot raise its own
[agents.routing]           # strategy · soft_limit · hard_limit · fallback · timeout_seconds
strategy = "hybrid"
[agents.review]
required = true               # require an independent pass before job readiness
lenses = ["arch", "testing"]  # optional focus for the single reviewer
allow_skill_overrides = []    # built-in names the project may replace
[agents.verify.default]
commands = ["cargo test"]     # trusted job commands from the base branch
# [agents.resources] sets per-step and slice memory limits.
# Who has which CLI/plan/model is NOT here: it lives in each person's git-ignored midas.local.toml
# (`[agents.<cli>]`, `[routing]`, `[quota]`, `[resources]`). Unknown keys in either file are errors.

[dev]                      # `midas dev` — concurrent process runner (+ optional pscale tunnel)
tunnel  = true             # raise the pscale tunnel first (migrate = false to skip auto-migrations)
proxy   = "web"            # serve this process at http://<project>.localhost (<name>.<project>.localhost per worktree)
processes = [
  { name = "api", cmd = "cargo run", cwd = "app/api", port = 8080 },
  { name = "web", cmd = "bun run dev", cwd = "app/web", port = 5173 },
]

[dev.env]                  # set on every process over its .env files; ports are this instance's (+10 per slot)
BACKEND_URL = "http://127.0.0.1:{port.api}"   # also {port.db} (tunnel), {url}, {host}, {name}, {slot}; `{{` is a literal brace
PUBLIC_URL  = "{url}"

[deviations]               # ledgered escape hatches: convention id → reason
"FE-0004" = "web-only — no Capacitor adapter switch"
# a deviation entry against a `hard`-escape rule is itself a check failure
```

Claude and Codex default to premium with a 15% reserve. Grok and agy default to non-premium
with zero reserve. Set `premium` or an explicit `reserve` per agent in
[`midas.local.toml`](../midas.local.toml.example). An explicit reserve always wins.

## Subscription budget and backfill

```sh
midas budget
midas budget --json
midas agent status --refresh --json
midas job queue add SWA-123 --goal "Give a second opinion on the parser" --agent codex
midas job queue add ../tests.json --permission workspace-write --branch feat/parser-tests
midas job queue list --json
midas job queue remove 2
midas job queue run-due --json
```

Only `agent status --refresh` asks enabled Omarchy collectors for new limits. Each collector
gets six seconds. A failed refresh adds a warning and leaves cached data available. Omarchy
owns the cache. The budget and job commands always use local snapshots.

**Reading a budget.** JSON contains `as_of`, `estimate` and `plans[]`. Times are Unix seconds
and proportions are fractions. Plans identify the provider, optional plan name, premium flag,
reserve, readiness, staleness and `windows[]`. Each window includes its label, `used`, `unused`,
`reserve`, `in_flight`, `pending`, `available`, nullable `resets_at`, and `scope` with `kind` equal to
`plan` or `model` and a model name for the latter. A past reset displays zero used.
Available headroom accounts for both the reserve and policy hard limit, then subtracts
outstanding estimates. Providers can report different sets of windows.

Each call holds five percentage points in each applicable window while running. A completed
call stays in `pending` until a dated snapshot is newer than its finish time. With no fetch
timestamp, only live calls can be counted.
The check includes calls on other branches and in other repositories sharing the state directory.
Unknown default models count against all their provider's windows. Starts, resumes and required
reviews that would cross a limit stop as `limited`, even with `--agent`. For example, 80% used
and a 15% reserve leave room for one estimated call. Foreground jobs warn about missing or stale
limits. Actual charges can exceed estimates, and interactive sessions can spend quota independently.

**Queue behavior.** Add accepts the same brief or offline SWA form as `job start`. It saves a
copy of the resolved brief and branch in SQLite for this project. The default is read-only.
Writing tests requires explicit `workspace-write`, allowed paths, a non-primary branch and a
trusted verification profile. Full access is unavailable. The current base policy and normal job
gates apply at dispatch. No work starts on add. List returns pending entries in insertion order.
Add returns one entry with `id`, `brief`, `permission`, `no_context` and nullable `agent`. Remove returns
`{removed: id}` or exits 2 for an unknown ID.

Run-due selects at most one eligible item per invocation, oldest first. It requires all of the following.

- No running midas job and at least 2 GiB and 20% of total RAM available according to Linux
  `MemAvailable`. One-minute load must be below 0.75 times the available CPU count. Unknown
  memory or load defers the run.
- Fresh, complete, ready limits fetched after the provider's last finished job. All longest applicable windows and any of unknown duration
  must reset within six hours with at least 30% unused. An unknown model cannot
  qualify on a model-only window.
- At least ten percentage points left before the cutoff in every applicable window. This
  covers the estimate plus a five-point margin. Independent reviewers need the same fresh
  headroom, even when their own reset is later.

Unreadable entries appear in the list as `{id, reason}`. Dispatch skips invalid or currently
unrunnable items and leaves them pending. Whether the run defers or launches a job, the
summary lists each skipped item and its reason. JSON includes these in `skipped` as an array
of `{id, reason}`.
Deferral exits 0 with `{ran: false, reason, skipped}`. A launch returns the ordinary job manifest with
`queue_id` and uses ordinary job exit codes. The item leaves the queue atomically when its job
starts. Dispatch rechecks load and plan windows after checkout under the admission lock.
A late deferral rolls back new clean worktrees and unchanged new branches. Budget, admission
and queue checks also recover abandoned job owners after a crash.
Inspect the handoff before an explicit foreground resume.

### Example systemd user timer

These example files are documentation only. Adjust the project path, executable and PATH for
the account running the service. The timer never refreshes collectors or starts a daemon.

`midas-backfill.service`

```ini
[Unit]
Description=Run one eligible midas brief

[Service]
Type=oneshot
WorkingDirectory=%h/Projects/example
Environment=PATH=%h/.local/bin:%h/.cargo/bin:/usr/local/bin:/usr/bin:/bin
ExecStart=%h/.cargo/bin/midas job queue run-due --json
```

`midas-backfill.timer`

```ini
[Unit]
Description=Check for unused subscription allowance

[Timer]
OnStartupSec=5min
OnUnitInactiveSec=15min
Unit=midas-backfill.service

[Install]
WantedBy=timers.target
```

## Agent permission profiles

| Profile | claude | codex | grok | agy |
| --- | --- | --- | --- | --- |
| `read-only` | `--permission-mode plan` | `-s read-only` | `--sandbox read-only --always-approve` | ineligible |
| `workspace-write` | `--permission-mode auto` | `-s workspace-write` | `--sandbox workspace --always-approve` | `--mode accept-edits --sandbox` |
| `full` | `--dangerously-skip-permissions` | `--dangerously-bypass-approvals-and-sandbox` | `--sandbox off --always-approve` | `--dangerously-skip-permissions` |

## Read-only councils and reviews

```sh
midas agent council --lenses arch,security,ux "Where could retries lose data?" --dry-run
git diff | midas agent council --skill code-review --stdin --synthesizer claude
midas agent council --no-synthesis --timeout 90 "Check the migration plan" --json
midas agent review --base main --focus "Backwards compatibility" --json
```

**Review** sends the committed three-dot diff from the merge base to HEAD to one reviewer,
excluding a detected caller. The default base is the resolved policy trunk, preferring
`origin/<trunk>` over the local branch. Use `--base` to change the comparison or supply a
missing ref. This never changes the policy source. An empty or unresolved comparison exits 2.
Diffs over 1 MiB fail before launch. A dirty checkout produces a warning and `review.dirty = true`.
For unstaged edits pipe `git diff` to a council with `--stdin`. Use `git diff --cached` for staged edits.

**Council** defaults to `arch,security,ux`. Other presets are `simplicity`, `testing`, `perf`,
`product` and `docs`. Custom names are also accepted. Up to three distinct eligible agents run
in parallel, one per lens when possible. Additional lenses are distributed across the same calls.
The highest-ranked eligible agent for the question synthesizes agreements, disagreements and
ranked actions. Select another with `--synthesizer` or skip that call with `--no-synthesis`.

Both commands accept `--strategy`, `--exclude`, `--second-opinion`, `--allow-nested` and
`--timeout` (seconds per call, including synthesis). `--dry-run` previews exact argument arrays
with placeholder paths and a null `artifact_dir`, without launching agents or creating artifacts. Every call uses read-only
flags. agy is ineligible because headless plan/sandbox mode cannot reliably guarantee read-only
access. Disabled agents, excluded callers and agents at their quota or reserve cutoff cannot
participate, even as a named synthesizer. No member is retried or replaced.

**Skills** bundle instructions and lenses. Use `--skill` in place of `--lenses`. The binary
includes `code-review`, `architecture-audit`, `design-critique` and `research`. To add a project
skill named `rollout`, put the following in `.midas/skills/rollout/SKILL.md` and pass
`--skill rollout`. The TOML header only accepts `lenses`.

```md
+++
lenses = ["testing", "compatibility", "docs"]
+++
Check the rollout order, the rollback path and how operators will detect a bad deployment.
```

A project can override a built-in only if its exact name appears in
`[agents.review] allow_skill_overrides` in the trusted policy. Ignored overrides produce a warning. The report shows the source.

**Reports** live under `$XDG_STATE_HOME/midas/councils/<timestamp>-<pid>-<kind>/` (default
`~/.local/state/midas/councils/`). The run directory is private (0700 on Unix). Keep it outside
the checkout. It contains the original `prompt.md`, `manifest.json` and one directory per agent
and executed synthesis. Each call saves `prompt.md`, `output.md` and `stderr.log` (last 64 KiB).
Codex also saves its transcript and final message when available. These files can contain private
source and logs. Each saved run prunes completed councils and reviews older than 30 days.
Remove the run directory earlier if needed.

`--json` emits the same object as the manifest. Dry runs have planned calls and no manifest.

| Fields | Meaning |
| --- | --- |
| `kind`, `dry_run`, `permission`, `strategy`, `policy_source`, `timeout_seconds` | Effective command and policy |
| `cwd`, `artifact_dir`, `skill`, `review`, `excluded` | Absolute paths, optional skill source and review refs, and exclusion reasons keyed by agent |
| `members[]`, `synthesis` | Individual calls. Synthesis is null for review or `--no-synthesis` |
| `ok`, `read_only_violation` | Overall success and working-tree integrity |

Each call records `agent`, `model`, `lenses`, `command` (program then arguments), `directory`,
`status`, `exit_code`, `duration_ms`, `read_only_violation`, `output` and `stderr_tail`.
Status is `planned`, `ok`, `empty`, `failed`, `timeout`, `interrupted`, `violation`, `error` (artifact I/O) or `skipped`.
Exit code and duration are null before execution. Timeouts use 124 and interrupts use 130.

An interrupted command exits 130. Other failed calls give exit 2 while preserving the other results. Only successful reports go to
synthesis. Interrupts, a changed or unverifiable tree, or zero successful members skip synthesis.
The fingerprint covers HEAD, index, tracked changes and untracked file metadata. Git-ignored files
and edits reverted between snapshots can escape detection. Overlapping calls share the checkout,
so a violation means the tree changed during the observation window. It cannot prove who wrote it.
This backstop also checks root `.env`, `.env.local` and `midas.local.toml` metadata. It cannot
observe unrelated refs, network activity or outside writes. Outside Git the council compares
directory entries and metadata up to 4,096 entries and refuses larger trees.
Nested launches need `--allow-nested` and cannot exceed their parent’s permission or request full.

## Preview lifetime

Job previews stop after 30 idle minutes by default. Human sessions start pinned unless a proxy
route or Linux app port can track activity. Explicitly unpin to enable the timer anyway. Watched file changes and connections through
the midas proxy reset the timer. Linux also samples established TCP connections on declared
ports once per second. A long-lived WebSocket can keep a preview active. Short direct requests
can be missed. Logs do not count. Pin a session for long builds or work without these signals.

```sh
midas dev web --idle-seconds 900
midas dev --pin
midas dev --pin-running
midas dev --unpin-running
midas dev --job J18f9a2b3c4d5e6f01a2b
```

Run either control flag from another terminal in the same project to affect its live previews.
Unpin gives a fresh idle interval. `--kill-ports` asks a matching midas supervisor here to
release a declared port. Other listeners must be stopped by their owners.

A dev session launched by a job inherits that attempt. To attach one manually, use `--job`
while the job is running in the same checkout. A handoff stops all attached sessions, even
pinned ones. Independent sessions continue. The foreground supervisors watch private files
under `$XDG_STATE_HOME/midas/previews/` and only tear down their own child groups.

## Local tasks and claims

Linear Swarm is the human backlog. Local tasks coordinate agent sub-work and dependencies
for a Swarm ticket. Every `task add` requires `--swa SWA-123`, including `--brief`. Use uppercase
`SWA-` followed by a positive decimal number without leading zeros. Any label in the JSON must
match. Missing, malformed or conflicting labels exit 3. No command fetches or updates Linear.
Standalone jobs, queue entries and context previews do not create tasks.

Workers share one SQLite database under `$XDG_STATE_HOME/midas`. Even listing tasks migrates
older job databases to v5. Upgrade midas on every client that uses this store before sharing it.
The released 0.10 CLI does not use this database. No downgrade is provided.

Run in a Git project or pass `--root`. Linked worktrees share tasks. Group primary checkouts
with `[jobs] sibling_clones` including your own path. Order affects job lookup only. Midas
remembers the grouping in SQLite even after reordering or removing the setting. It refuses
to combine two populated graphs. On Unix filesystems with creation times, a same-filesystem
rename preserves the Git directory identity. Elsewhere the key falls back to the checkout path.
Keep sibling paths current. If the Git directory identity changes, midas can recover the
mapping from a retained job at the same primary path and relative project when its policy
commit exists in the new checkout. Changing both the identity and path can lose the mapping.

**Build a dependency graph.** Use the numeric IDs printed by `add`. These examples assume 1,
2 and 3. A brief is copied at add time and uses the [job schema](#durable-local-jobs).

```sh
midas task add "Check empty input behavior" --swa SWA-123
midas task add --swa SWA-123 --brief ../parser.json --blocked-by 1
midas task add "Review parser docs" --swa SWA-123 --blocked-by 1
midas task block-on 3 2
midas task ready --json
midas task show 3
```

Repeat `--blocked-by ID` for multiple prerequisites. Use `block-on ID BLOCKER` while ID is open
and unclaimed. Repeating an edge is safe. Cycles, missing blockers and cross-project edges fail
without partial changes. A task becomes ready when it is open, all blockers are closed and no
claim is live. Listing ready work does not reserve it.

Use `midas task unblock 3 2` to remove that edge. To abandon open, unclaimed work, first
remove any edges that depend on it, then run `midas task remove 3`. Removal drops its own
prerequisites. Abandoned jobs remain subject to the retention window. It never marks the work completed.

**Older tasks.** Run `midas task unlinked` to find open, unclaimed tasks with missing or malformed
labels, including blocked work. `show` and otherwise eligible entries in `ready` also display a diagnostic `reason`.
Skip those entries when dispatching work. Manual claims, job starts and resumes refuse them.
Repair open, unclaimed work with `midas task link 3 --swa SWA-123`. This preserves dependencies
and IDs. To correct a valid but mistaken label, add `--force`. The same claim and live-job
checks apply. Existing claims, reviews and closed history stay intact.

**Manual workers.** Use a consistent owner name and the generation returned by the successful
claim. Here the worker renews once and closes the completed task.

```sh
midas task claim 1 --owner worker-a --lease-seconds 300 --json
midas task heartbeat 1 --owner worker-a --generation 1
midas task close 1 --owner worker-a --generation 1
```

To give the task back unfinished, use `midas task release 1 --owner worker-a --generation 1`
in place of `close`. Leases last 300 seconds by default, configurable from 1 to 86400 seconds.
A heartbeat renews for the original interval from now. Expiry allows takeover. Until replacement
or a dependency edit, the matching worker can still renew, release or finish. After expiry or release a new claim
increments the generation, even for the same owner. Stop work if a renewal fails. A stale
generation cannot change the current claim. Owner names identify workers and provide no authentication.

**Supervised jobs.** Start on a ready task directly. The supervisor makes its own claim.
For goal text, `add` also accepts `--allow` (repeatable), `--branch` and `--verify`.

```sh
midas task add "Fix parser tests" --swa SWA-123 --allow cli/tests/ --branch fix/parser-tests
midas job start --task 4 --permission workspace-write --json
midas job report J18f9a2b3c4d5e6f01a2b
# After reviewing and committing the verified edits in the job checkout
midas job accept J18f9a2b3c4d5e6f01a2b
```

Substitute the returned task and job IDs. A task without allowed paths defaults to read-only.
A scoped task uses the usual job policy. `--branch` and `--verify` can override the saved choices
for that job. A start or resume claims in the same transaction that records the attempt. A job
renews every five seconds for 60 seconds and retries database errors for up to one lease. Manual updates cannot change a job claim. On lease
loss, the supervisor stops its own work and refuses a late success. Expiry permits an explicit
takeover. While the job still holds its owner lock, `remove`, `block-on` and `unblock` refuse
to displace it even if a heartbeat is late.

A verified job moves the task to `review`, keeping dependents blocked until human acceptance.
`job accept` closes it. `job accept J18f9a2b3c4d5e6f01a2b --reject --reason "Missing test"` reopens it.
If the branch is gone, reject without `--commit` to record revision `unknown`.
Failure, cancellation and interruption release the claim. After a crash it expires automatically
or job recovery releases it earlier. Inspect leftover edits before resuming. Task claims cover
only workers sharing this local database. They cannot prevent edits from a disconnected worker.

**Output and errors.** Each command supports `--json`. `ready` and `unlinked` return task arrays in ID order.
An unreadable brief has `brief: null` and a diagnostic `reason`. It cannot be claimed.
Use `remove` to discard it. Removal returns `{"removed": 3}`. Other commands return one task. Fields are `id`, `brief` (including nullable `swa`), `status`
(`open`, `review` or `closed`), `blocked_by` (all direct blocker IDs), `unresolved` (still open
or in review), `generation` and nullable `owner`, `lease_seconds`, `expires_at` (Unix seconds)
and `job_id`. Expired lease fields are null. The job ID stays visible during review and after
acceptance. Exit 0 means success, including an empty ready list. Exit 1 indicates a tool error,
2 a rejected operation such as a lost race, and 3 a usage error detected by the command.

## Durable local jobs

Start from a clean Git worktree. Pass a goal directly to run without a ticket or brief file.
An inline goal without a label or allowed paths defaults to read-only. Repeat `--allow` for
each repository-relative glob or directory. With allowed paths, the base policy sets the
default permission. Use `--permission` to request a specific mode.

```sh
midas job start --goal "Explain how empty values are parsed"
midas job start --goal "Fix empty values" --allow cli/src/ --allow 'cli/tests/*.rs' \
  --permission workspace-write --branch fix/empty-values
```

For a reusable brief, save JSON outside the checkout, for example in
`../parser.json`. A writing job needs a goal, at least one allowed path and a verification
profile defined on the base branch. Only the goal and allowed paths are required in the file
when the base defines `[agents.verify.default]`. Unknown keys are errors.

```json
{
  "goal": "Fix parsing of empty values and add a regression test",
  "branch": "fix/empty-values",
  "allowed_paths": ["cli/src/parser/", "cli/tests/*.rs"],
  "non_goals": ["Changing the file format"],
  "acceptance": ["Empty values round-trip"],
  "verification": "default",
  "swa": "SWA-123"
}
```

Each of these starts a separate job. Pick one. SWA labels are stored locally and never fetched.

```sh
midas job start ../parser.json
midas job start SWA-123 --brief ../parser.json --agent codex
midas job start SWA-123 --goal "Fix empty values" --allow cli/src/ --branch fix/empty-values
```

`--branch` overrides the brief branch, which defaults to the current branch. Jobs reuse the
checkout Git lists for that branch. To check multiple clones, set `[jobs] sibling_clones`
in primary or XDG local config to an ordered array of absolute primary paths including your own.
For Midian, put the local coding worker first. Jobs ignore the linked checkout's personal config.
Otherwise flow opens a local branch, uses an existing origin tracking ref, or creates a branch
from the local policy revision. It registers a new instance without network or environment setup.
Writing in the primary checkout is refused. `--permission` follows the [agent profiles](#agent-permission-profiles)
and base ceiling. Full access requires confirmation on every attempt (`--yes` without a TTY).

The command stays in the foreground. It prints the job ID and progress on stderr and streams
agent stderr and verification output to `output.log`. The decoded final answer follows at exit.
When the job stops, the summary shows the checkout and commands to review and accept the job
or resume it. It also points to `handoff.md` when available.
In another terminal, substitute the printed ID for `J18f9a2b3c4d5e6f01a2b` below. Logs show a
snapshot of all attempts. Cancel requests go to the current supervisor.

```sh
midas job status --json
midas job status J18f9a2b3c4d5e6f01a2b
midas job logs J18f9a2b3c4d5e6f01a2b
midas job report J18f9a2b3c4d5e6f01a2b
midas job cancel J18f9a2b3c4d5e6f01a2b
midas job resume J18f9a2b3c4d5e6f01a2b --agent claude
```

**Gates.** Before launching, midas pins the base policy from the primary repo's
`origin/<trunk>` or local `<trunk>`. It requires a locally available commit containing
`midas.toml`. `--verify NAME` selects a named profile over the brief's choice. Read-only jobs
can omit verification when there is no default profile. Commands run sequentially via
`sh -c` (Windows `cmd /C`) with the policy timeout per process. They run in the job checkout
outside the agent sandbox. Use trusted repositories because a base command can run branch code.

The patch covers the working copy against the starting HEAD, including nonignored new files.
Scope checks include staged paths and both sides of renames. Patterns are repository-relative.
`src/` includes descendants, `src/*` matches immediate entries and `**` crosses directories.
Scope is checked after the agent writes and before any verification commands.
Changes to root or project `.env`, `.env.local` or `midas.local.toml` metadata stop the job.
Restore these files before resuming. Auth phrases in failing tests are diagnostic hints. Drift, failed checks and changes to
the snapshot block readiness. With `[agents.review] required = true`, an independent read-only
provider reviews the brief, answer and exact patch (up to 1 MiB). The reviewer must finish with
`MIDAS_REVIEW: PASS`. All contributing providers and a detected caller are excluded.

**Recovery.** Auth or quota stops, failures, interruptions and cancellations leave a handoff.
Resume explicitly in the same worktree at the saved HEAD and tree. A new attempt uses current
base policy and keeps the prior report in `previous.md`. Even with `--no-context`, the writer
receives the previous stop reason, answer and failing commands with exit codes as untrusted
evidence (up to 1,536 estimated tokens total). By default the writer also receives a
[bounded brief](#context-and-outcome-learning) with attempt outcomes and the last checks. The provider stays the same unless changed with `--agent`.
If the supervisor died before checkpointing, inspect the checkout first. Resume snapshots the
remaining edits before proceeding. If a check or reviewer changed files after the checkpoint,
inspect them and use `midas job resume J18f9a2b3c4d5e6f01a2b --adopt-changes` for a writing job. The original
patch stays in the attempt alongside the adopted snapshot. HEAD and branch must still match. No job daemon runs between attempts.

**Job resources.** On Linux the agent, required reviewer and each `heavy = true` verification
command run as transient user scopes under `midas.slice`. Light checks run directly. Set
`memory_high`, `memory_max` and `slice_memory_max` in base `[agents.resources]` or local
`[resources]` using K/M/G/T sizes. The tighter value wins per key. Defaults are 75% of the
per-step maximum, a quarter of RAM and half of RAM respectively. `midas agent config check --json`
shows effective bytes. Use one state directory per user manager. Each distinct cap has its own
child slice, restored to infinity after the last job. Scopes stay available through preview
handoff. Stop failures appear in job warnings and events. Set `MIDAS_NO_SYSTEMD=1` to disable
manager access. Parallel agents are allowed. Only heavy profiles wait for a shared
lock, visible in `job status` and cancellable with `job cancel`. If systemd setup fails,
midas warns and uses ordinary process groups without memory limits. It never retries a started
command. The job manifest records requested limits and attempted scope identities.

**Human decision.** The job stops at `ready-for-review`. Inspect the patch and commit it yourself
in the job checkout. Acceptance checks the job branch tip against the verified tree and requires
one commit directly on the recorded starting HEAD. To pin a specific tip, pass its full SHA.
Read-only jobs use the original HEAD. Rejection preserves edits and records the current branch tip, including a tweaked commit.
If the tip cannot be resolved and you omit `--commit`, rejection records `unknown`.

```sh
midas job accept J18f9a2b3c4d5e6f01a2b --reason "Reviewed and tested"
midas job accept J18f9a2b3d7e803c42b6c --reject --reason "Missing the empty-input case"
```

**State and JSON.** SQLite at `$XDG_STATE_HOME/midas/state.sqlite3` (default
`~/.local/state/midas/state.sqlite3`) owns the history. Keep state outside the checkout.
`jobs/<id>/` holds private exports, including the brief, manifest, events, patch, checks, log,
Markdown report, handoff on failure and outcome after a decision. Attempt directories retain
earlier patches and required reviews. These files can contain private source and diagnostics.
Jobs survive checkout removal.

**Retention.** Job starts, resumes, decisions, queue additions and context previews clean up
local state without a daemon. After 30 days from the last job update, midas can remove
accepted and rejected jobs, their attempts, events, outcomes, artifact records and
`jobs/<id>/` directories. Closed tasks retain their brief, status, generation, job ID and
dependencies even after the job expires. Open, claimed and review tasks protect their jobs.

Cancelled, failed and interrupted jobs expire only if their task has closed or been
removed. Standalone stopped jobs remain resumable. Cleanup skips busy owners, running jobs,
pending reviews, auth and quota stops. Tasks, queued briefs and checkouts never expire.
Failed directory cleanup retries on a later write.
An unsafe directory produces a warning and leaves that job for a later pass. Nested agent
previews, read-only stats and routing explanations never run retention cleanup.

With `--json`, listing returns an array, logs return `{id, log}`, and single-job results
return the manifest. Most fields describe the latest attempt. The `usage` array spans attempts.
Each call lists `attempt`, `role`, `agent`, `model`, nullable `finished_at` (Unix seconds) and `tokens`. Counts come from the provider's
JSON result or Codex turn completion. The value is `"unknown"` when counts are unavailable,
otherwise an object with `input_tokens`, `output_tokens`, nullable `cached_input_tokens` and
nullable `cache_creation_input_tokens`. Providers differ on whether input includes cached tokens.
Avoid summing the cache fields into a cross-provider total.

| Fields | Meaning |
| --- | --- |
| `id`, `brief`, `repository`, `worktree`, `branch` | Local ID, resolved brief and checkout identity |
| `base_sha`, `policy_sha`, `result_tree`, `patch_sha256` | Starting commit, policy commit and nullable snapshot IDs |
| `agent`, `model`, `permission`, `contributors`, `attempt`, `duration_ms` | Selected provider, optional model, permissions, providers used, attempt number and elapsed time |
| `category`, `no_context` | Goal classification (nullable on legacy jobs) and whether the writer opted out of context |
| `project_key` | Stable local task project identity recorded on new jobs, including backfill |
| `task` | Present for task jobs with `id`, `generation` and the local `project` key |
| `queue_id`, `usage`, `warnings` | Optional originating queue ID, per-call usage and cleanup warnings |
| `limits`, `units` | Requested memory budgets in bytes and attempted scope names and ownership labels |
| `status`, `reason`, `answer`, `review` | Current state, detail, bounded answer and optional reviewer report |
| `changed_paths`, `scope_drift`, `checks` | Path lists and ordered `{command, exit_code, duration_ms}` results |
| `outcome` | Null until the single human decision, then `{revision, accepted, reason}` |

States are `running`, `blocked: auth`, `limited`, `failed`, `interrupted`, `cancelled`,
`ready-for-review`, `accepted` and `rejected`. A stopped start or resume exits 2, or 130 for a
supervisor interrupt. Successful inspection and acknowledged cancellation exit 0.

## Context and outcome learning

### Preview a brief

```sh
midas context 4 --budget 1200
midas context J18f9a2b3c4d5e6f01a2b --budget 2500 --json
midas context SWA-123 --goal "Fix the parser regression" --allow cli/src/ --budget 1800
```

Use a numeric task ID in its project, a job ID from `job status`, or a Swarm label with
`--goal`. Only the Swarm form accepts `--goal` and repeatable `--allow`. No ticket is fetched.
Viewing a task works in any state and never claims it. The brief includes the goal, allowed paths,
non-goals, acceptance criteria, relevant conventions, files and symbols, recent attempts and the
latest recorded verification commands and exit codes. A missing check is shown as `none`.

Task and Swarm previews read committed HEAD. Job context reads the saved base and policy
commits from the primary repository. The manifest pin selects an embedded standard. Up to
eight conventions are ranked by goal and stack relevance. Git supplies regular tracked paths.
Only paths matching scope or goal words enter the ranking. Matching declaration names
refine the order, splitting camelCase into words. The scan considers up to 64 source files
(64 KiB each) and shows up to 12 paths. This offline heuristic can miss dynamic symbols
and ignores uncommitted edits, symlinks, env files and personal config.

Previews initialize or upgrade the local job database and can record project aliases
for task lookup. They cache declaration names by Git blob hash, keeping the newest 4,096
entries on insertion. Entries expire 30 days after insertion. Cache hits do not extend the
window. Older entries without dates get 30 days from the v4 upgrade. A miss rebuilds names
from committed blobs. Previews never claim tasks, recover jobs or modify the checkout.

A task uses its own job history. Otherwise a matching SWA label also links jobs in the same
repository and project. The brief shows eight recent finished attempts plus the last verification
if older. Accept or reject applies only to the final attempt of the corresponding job.

`--budget` accepts 1 to 1,000,000 estimated tokens and defaults to 2,500. The estimate is
`ceil(UTF-8 bytes / 4)`. One byte is reserved for the human output newline. Short sections
give unused space to longer ones. Very small budgets prioritize the goal. JSON returns
`{budget, estimated_tokens, truncated, text}`. The budget covers `text`, excluding JSON framing
and escaping. Provider tokenizers can count differently.

### Include context in jobs

Writers receive the complete JSON contract once. The additional budget goes to checks,
attempts, conventions and files as untrusted evidence. It cannot change permissions, scope
or verification. Both previews and jobs mark failed sections unavailable and warn while
keeping the others. Jobs save these hints in `attempt-N/context.md` when possible.
A failed export warns and the writer still receives the hints.
Use `--no-context` on `job start`, `job queue add` or `job resume` to omit these hints on that and
future attempts. Independent reviewers retain their separate inputs.

```sh
midas job start --task 4 --no-context
midas job queue add SWA-123 --goal "Review parser tests" --no-context
midas job resume J18f9a2b3c4d5e6f01a2b --no-context
```

### Measure outcomes and inspect routing

```sh
midas stats --by agent,category --json
midas stats --by category
midas stats --by agent
midas agent explain -p "Refactor the parser" --json
```

Run `stats` inside a Git project or use `--root`. Stats reads retained, non-running jobs for
that project without starting, recovering or migrating anything. Linked worktrees and configured
sibling clones share the [task project identity](#local-tasks-and-claims). Independent clones
and different project directories have separate histories. Grouping siblings preserves prior
job keys. Stats and learning warn and skip unavailable siblings. Older jobs use the saved task key
or, for keyless jobs, an exact primary checkout and relative project match. Unattributed jobs
are excluded. Choose one or both dimensions in either order. The default is `agent,category`.
JSON returns `{project, by, groups}` with the primary project path and an empty array when
there is no matching history.
Each group has its requested dimensions and the following fields.

| Fields | Interpretation |
| --- | --- |
| `jobs`, `accepted`, `rejected` | Distinct jobs and explicit human outcomes. Unreviewed jobs count only in `jobs`. |
| `test_failures`, `scope_drift` | Attempts with a nonzero verification exit or any out-of-scope path, charged to the writer of that attempt. |
| `ms_per_accepted` | Mean recorded running time of accepted jobs, including retries. Excludes time awaiting the human decision. |
| `tokens_per_accepted`, `metered_accepted` | Mean reported input plus output across all calls in accepted jobs, including retries and reviews, and the number with complete usage. |

Both means are null without acceptances. Token means are also null if any accepted job lacks
complete usage. Cache subtotals are never added separately. Job counts, verdicts and costs
belong to the final writer and original goal category. An earlier writer can have failed
attempts and zero final jobs. Older jobs use the current classifier on the saved goal.

Learning uses only this project’s human decisions from the last 30 days, even if a task
keeps an older job on disk. It excludes jobs with multiple writers
and rejections with revision `unknown`. Stats still includes those outcomes. For an agent with
`n` decisions in the category, the weight is `0.25 × n / (n + 10)`. Fit is the prior plus
that weight times the difference between the agent’s acceptance rate and the pooled category
rate, clamped to 0–1. There is no minimum sample count. A single decision gets 2.27% weight
and ten get 12.5%, half the 25% ceiling. A sole sampled writer and writers without samples keep their priors.
`agent explain --json` names the primary path in `outcome_project` (null when no project
can be resolved, which leaves fit at the prior). It includes `ranking[].affinity` with `prior`, nullable `observed` and
`pooled` rates, `samples`, `weight` and `effective`. Human output shows the same breakdown. Missing history
uses priors. A read failure also warns. One-shot runs, job writers and backfill use this fit.
The existing permission, eligibility, quota and explicit selection rules still apply. Reviews
and councils keep static fit because a job outcome rates the final work.

## `registry/conventions.json` — the embedded catalog

The machine-readable mirror of `standards/`. One object per convention; `midas check` reads this (from
the binary, not disk):

```jsonc
{
  "version": "0.4.1",
  "conventions": [
    {
      "id": "BE-0010",
      "title": "Outbound HTTP only through the pooled Http seam",
      "layer": "backend", "stack": "rust",
      "tier": "check", "escape": "hard",
      "check": { "kind": "banned-call",
                 "pattern": "reqwest::Client::new", "allow_in": ["src/http.rs"],
                 "globs": ["src/**/*.rs"] },
      "doc": "backend/conventions.md#be-0010"
    },
    {
      "id": "FE-0009", "title": "No business logic in components",
      "layer": "frontend", "stack": "svelte",
      "tier": "review", "escape": "hard",
      "doc": "frontend/conventions.md#fe-0009"
    }
  ]
}
```

Check globs/paths are **layer-relative** (`src/**/*.rs`, not `app/api/src/**/*.rs`) — the project's
`midas.toml [layout]` maps each layer onto the repo (defaults: `backend = "app/api"`,
`frontend = "app/web"`), so the same registry checks midian's monorepo, a scaffolded service, and
any other shape.

**Mechanical check kinds** (`tier: check`): `banned-call` (regex/substring + allow-list + globs),
`file-structure` (paths must / must-not exist), `banned-file` (paths that must be gitignored —
OPS-0012), and `managed-block` (the version-stamped agent-doc block, AGT-0001) are **implemented**;
`artifact-hash` (generated file in sync with its source — `.sqlx`, OpenAPI, TS client) is carried in
the registry (BE-0014/FE-0006/OPS-0003) but deferred — the engine reports it `skipped`;
`provenance-drift` and `clippy` exist in the engine's vocabulary but no entry uses them yet (clippy
runs directly in CI via `[lints]`). A rule is `check`-tier **only if it carries a real spec**.
**Semantic** (`tier: review`): delegated to the **external review agent** (never run by `midas check`),
prompt in `standards/review-agent-prompt.md`.

## Semantic pass — delegated, not embedded

The CLI adapters used by `midas agent` are separate from the mechanical gate. For the semantic
(`review`-tier) pass, the team's review agent (Cursor, Claude, CodeRabbit, Copilot) acts as host.

- It **reads `standards/`** for the `review`-tier convention text (each entry's `doc` points at it;
  the turnkey prompt is `standards/review-agent-prompt.md`).
- It **calls `midas check --json`** for the mechanical baseline + the deviation ledger, then combs the
  diff itself.

`midas check`'s `--json` reports only a **delegated count** in its `semantic` block
(`{delegated, semantic_strict, note}`); it produces no findings of its own and never blocks the gate
on semantic concerns. Combing a diff for high-value review points is a fast-commoditizing capability
(CodeRabbit, Copilot, Cursor, Claude review) — we **buy/wrap it, not build it.** The defensible,
build-it-ourselves core is the deterministic mechanical engine + conformant-by-construction
scaffolding. (Earlier drafts embedded a `CursorReviewer` / `AgentReviewer` trait that `midas` drove;
that has been removed.)

## Embed mechanism

`registry.rs` embeds `registry/conventions.json` (+ the frozen `registry/history/*.json` snapshots)
via `include_str!`; the managed-block template lives in `cmd/sync.rs`. The **crate version is the
standard version** — a build-time test (`binary_version_equals_embedded_standard_version`) fails
when `cli/Cargo.toml` and the embedded registry diverge, so `midas --version` *is* the standard it
enforces — no checker/rules skew, no repo fetch to run `check` (`SPEC.md §7`). (Codemods will be
embedded the same way once `upgrade` lands.)

## Managed-block sync

`midas sync` writes/updates a delimited region in each repo's `AGENTS.md`:

```
<!-- midas:0.4.1 -->  … generated content …  <!-- /midas -->
```

Algorithm: find the delimiters; replace the span (or append if absent); never touch bytes outside it.
The stamp is the project's `midas.toml` `[standard].version` pin (else the binary's embedded
standard) — one source of truth for AGT-0001 / `sync` / `doctor`. `midas sync --check` (and
`midas check`) flag a missing/stale-version block as `check`-tier drift.

## Distribution

Single static binary (musl, rustls — no OpenSSL). Released from this repo on the one SemVer git tag
(cargo-dist or equivalent). A future `midas upgrade` swaps the binary to the pinned/`--to` version and
runs `codemods/<from>-<to>/`.

## Build order

1. **`core` kernel** (`cli/src/core/`) — global flags, `Output`, exit-code mapping, `confirm`, config
   loader, tty, tracing. (Locks `standards/cli` `CLI-0001…0005` by construction.) ✅ built.
2. **`midas flow`** — port `scripts/midflow` (Go) faithfully into Rust subcommands; lift its hardcoded
   config into `[flow]`. (Defines the CLI standard in practice.) ✅ built (start·sync·ship·tag·end·status).
3. **embed** `registry/conventions.json` + version via `include_str!` + the lockstep-version test. ✅ built.
4. **`midas check` (mechanical)** — banned-call, file-structure, banned-file, managed-block
   implemented (artifact-hash carried but `skipped`); layer-relative globs via `[layout]`; per-project
   `[check.allow]`; the `[deviations]` ledger + escape policy + exit `0/2/3`. ✅ built (fires real
   checks on this repo and on fresh scaffolds; catches planted violations on a fixture; a ledgered
   deviation for a `hard` rule is itself an error).
5. **`midas sync`** (managed-block writer) + **`midas doctor`**. ✅ built.
6. **`midas touch`** — deterministic scaffolding. ✅ built (`state`·`migration`·`component`·`module` — `module` writes the 4-file backend skeleton + wires `pub mod`); `handler`/`pane` ⬜ next.
6b. **`midas touch project`** — whole-project scaffold (`midas.toml` + agent docs + CI + dir shape, profile-aware), embedding the runnable `rust-service` (`--profile service`) and `svelte-app` (`--profile app`) skeletons. ✅ built & verified.
7. **`midas upgrade` + codemods.** ⏸ deferred (fleet-scale; build-trigger is "the agent-first software
   factory becomes real"). The stable convention IDs + the `midas.toml` version pin are the cheap
   anchors kept meanwhile.
8. **Semantic pass** — runs out-of-process via the team's review agent (consumes `midas check --json`
   + reads `standards/`, prompt in `standards/review-agent-prompt.md`).
   ⏸ no midas work beyond the `--json` contract.
