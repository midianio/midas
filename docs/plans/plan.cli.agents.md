---
kind: plan
scope: cli
status: in-flight
owner: matt
---

# Plan: fold air (ai-router) into midas

`air` is Matt's Python router for Claude, Codex, Grok and agy (Gemini). This build brings
headless routing and councils into midas and adds local execution, verification, resource
limits, task coordination, context and outcome learning. The port table below records the
features intentionally dropped or deferred after the four-model review.

**All seven phases are built on the feature branch.** Review, release, consumer upgrades
and retiring air are still pending. The installed CLI and personal tools are unchanged.
See the [CLI reference](../../cli/README.md) for flags, JSON fields and recovery procedures.

## What midas owns after this

| Area | Commands | Phase |
| --- | --- | --- |
| Routing and one-shot runs | `midas agent run · explain · status · config check` | 1, built |
| Read-only councils and reviews | `midas agent council`, `midas agent review` | 2, built |
| Durable jobs | `midas job start · status · logs · report · resume · cancel · accept` | 3, built |
| Resources | jobs as systemd user units in `midas.slice`; heavy-step queue; idle previews | 4, built |
| Subscription budget | `midas budget`, `midas job queue` (backfill) | 5, built |
| Tasks and claims | `midas task add · link · unlinked · ready · show · block-on · unblock · remove · claim · heartbeat · release · close` | 6, built |
| Context and learning | `midas context`, `midas stats` | 7, built |

midas never pushes, opens a pull request, or merges for an agent. A run ends with changes left in
the working tree (Phase 1) or a job that stops at "ready for review" (Phase 3).

## Config: two files, two owners

**`midas.toml`, committed: the shared engineering policy.** Repo facts, verification profiles, the
review gate, resource defaults, and the permission policy. It has no per-person sections: a
per-agent table there is a parse error.

```toml
[agents.permissions]
default = "workspace-write"   # read-only | workspace-write | full
max = "workspace-write"       # the ceiling; "full" must be opted into here

[agents.routing]
strategy = "hybrid"           # hybrid | quota | quality | spread
soft_limit = 0.85             # used fraction where the quota penalty starts
hard_limit = 0.98             # used fraction where an agent stops being eligible
fallback = true
timeout_seconds = 1800

[agents.verify.default]       # consumed from Phase 3
commands = ["cargo test"]
heavy = true                  # heavy steps queue (Phase 4)

[agents.review]
required = true               # job gate from Phase 3
lenses = ["arch", "security"] # focus for the Phase 2 reviewer
allow_skill_overrides = []    # names of built-in skills the project may replace

[agents.resources]            # consumed from Phase 4
memory_high = "6G"
memory_max = "8G"
slice_memory_max = "16G"
```

**`midas.local.toml`, git-ignored: one person's setup.** Which CLIs and plans they have, models,
which plans are premium and how much to hold in reserve, and local memory limits.

```toml
[agents.claude]
plan = "Team 5x"
premium = true                # default for claude and codex
reserve = 0.20                # default 0.15 for a premium plan, 0 otherwise
model = "fable"
fallback_models = ["opus"]    # used when the model's own quota window is exhausted
preference = 0.65             # 0.0–1.0, default 0.5

[agents.codex]
model = "gpt-6.3-astra"
effort = "high"

[agents.grok]
enabled = false               # default: enabled when the CLI is on PATH

[routing]
strategy = "spread"           # personal preference; loosens nothing

[quota]
usage_dir = "/home/me/.local/state/omarchy/agents/usage"
stale_after_seconds = 900

[resources]
memory_max = "6G"             # the tighter of this and the shared limit applies
memory_high = "4G"
slice_memory_max = "12G"
```

The file is looked up at the project root, then the primary checkout (ignored files do not follow
you into a linked worktree), then `~/.config/midas/midas.local.toml`. The first one found is used
whole. Jobs skip linked-worktree local files and consult the primary checkout and XDG config only.

**Auto-detection.** midas detects the CLIs on `PATH`, the usage files, and RAM. With no local file
it warns and uses safe defaults: every installed CLI enabled, each CLI's own default
model, and a per-job memory ceiling of a quarter of RAM. Claude and Codex default to premium
with a 15% reserve. Grok and agy default to non-premium with no reserve. Each setting can be
overridden independently, even in a partial agent table.

**Git-ignore.** `midas sync` appends `midas.local.toml` to the root `.gitignore` of any git repo it
runs in, so `midas adopt` and `midas doctor --fix` do too. `midas sync --check` reports a missing
entry as drift. `midas touch project` scaffolds it. `midas agent config check` fails if the file is
tracked.

## Safety model

1. **The policy comes from the base branch.** `[agents]` is read from `origin/<trunk>`, then the
   local `<trunk>`, then the primary checkout's file. The working tree's copy is validated but does
   not take effect until it lands, so a branch cannot loosen its own rules. The trunk name itself
   comes from `origin/HEAD` or the primary checkout when either exists, so a branch cannot appoint
   itself the base. Outside git the working file is used and reported as untrusted.
2. **Config fails closed.** Unknown keys, wrong types, out-of-range values, and parse errors are
   errors in both files. Nothing falls back to a looser default.
3. **Permission profiles are enforced by each CLI's own flags**, not by prompt text. A request
   above the repo's ceiling is refused. `full` also needs a confirmation (`--yes` when there is no
   terminal). Reviews and councils always run read-only. There is no extra-args passthrough.

   | Profile | claude | codex | grok | agy |
   | --- | --- | --- | --- | --- |
   | `read-only` | `--permission-mode plan` | `-s read-only` | `--sandbox read-only --always-approve` | ineligible |
   | `workspace-write` | `--permission-mode auto` | `-s workspace-write` | `--sandbox workspace --always-approve` | `--mode accept-edits --sandbox` |
   | `full` | `--dangerously-skip-permissions` | `--dangerously-bypass-approvals-and-sandbox` | `--sandbox off --always-approve` | `--dangerously-skip-permissions` |

   A read-only run that still changes the working tree is reported and exits non-zero.
4. **Fallback is narrow.** Another agent takes over only when the first one exits non-zero with a
   rate-limit or auth phrase in the tail of its own error output, and the working tree is
   unchanged. Never after a timeout or an interrupt. Never when the tree state is unknown and the
   agent could write. A `--model` is never carried to another provider.
5. **Timeouts and interrupts kill the whole process group**: TERM, a grace period, then KILL.
6. **Recursion guard.** A child agent gets `MIDAS_AGENT_DEPTH`. A launch at depth 1 or more is
   refused unless `--allow-nested`, and depth 3 is refused always. air's `AI_ROUTER_DEPTH` is
   honored and set too, so the two tools refuse each other while both exist.
7. **Prompts never ride in an oversized argv.** claude and codex read the prompt from stdin. grok
   and agy switch to a prompt file or stdin for large prompts.

## State layout

Phase 1 keeps no state: it reads the Omarchy usage files and writes a private scratch directory
that it removes after the run. Phase 2 saves each council and review in a private directory under
`$XDG_STATE_HOME/midas/councils/` (default `~/.local/state/midas/councils/`). The directory holds
the prompt, JSON manifest, per-call inputs, answers and stderr tails. From Phase 3:

```text
~/.local/state/midas/
  state.sqlite3            jobs, attempts, events, artifacts, outcomes, backfill, provider call times, tasks, dependencies, project aliases and blob facts
  jobs/<job-id>/
    manifest.json          agent, model, permission, base sha, worktree
    brief.json             goal, allowed paths, non-goals, acceptance, verification
    events.jsonl           append-only, exported from SQLite
    output.log             streamed, not buffered
    changes.patch
    checks.json
    report.md
    outcome.json           accepted or rejected, and why
    handoff.md             latest stopped attempt, until ready
    attempt-<n>/           preserved patch, handoff and optional review evidence
      context.md           exact added writer context when generated
      previous.md          preceding attempt report on resume
```

Job results live outside the worktree, so removing a worktree cannot lose them. SQLite is the
local authority; the JSONL files are an export. No midas daemon runs when idle.

## Phases

### Phase 1: routing and one-shot runs (built)

- `midas agent run -p <prompt>`: route, run headlessly, print the agent's answer. Flags:
  `--stdin`, `--agent`, `--model` (needs `--agent`), `--effort`, `--strategy`, `--exclude`,
  `--second-opinion`, `--permission`, `--no-fallback`, `--timeout`, `--allow-nested`.
- `midas agent explain -p <prompt>`: the decision, every agent's score breakdown, and the exact
  command `run` would use. It launches nothing.
- `midas agent status`: installed CLIs, plans, quota windows, and staleness.
- `midas agent config check`: validates both files and shows what is in effect. Exit 2 on error.
- All four support `--json`.

#### Decisions

- Classify locally and combine task fit, quota headroom, pacing and personal preference
  using strategy weights. Pacing rewards unused quota near reset. Phase 7 adjusts only fit.
- Enforce base policy in adapter flags. Refuse unsafe fallback after mutation, interruption
  or timeout. Keep routing explanations free of provider calls so inspection spends no quota.

### Phase 2: councils and reviews (read-only, built)

- `midas agent council --lenses arch,security,ux "<question>"` runs up to three distinct
  providers in parallel. Extra lenses share calls when fewer agents are eligible. `--stdin`
  adds context. The synthesizer merges successful reports into agreements, disagreements and
  ranked actions. Choose it with `--synthesizer` or use `--no-synthesis`.
- `midas agent review [--base <ref>] [--focus <concern>]` sends `base...HEAD` to one independent
  reviewer, excluding a detected caller. The diff base defaults to the policy trunk.
- Both use strict admission for every call, including synthesis. No exhausted-agent recovery
  or fallback. Each child has its own process group and timeout. Unix passes prompts on stdin,
  using Grok's `--prompt-file /dev/stdin`. On other platforms Grok reads the private prompt file.
- A failed call gives exit 2 even when another succeeds. Failed outputs and stderr never become
  findings. Changes detected against the shared baseline invalidate the run and suppress further
  synthesis. Overlapping calls may observe the same violation.
- `--dry-run` previews assignments and commands without launching or saving. `--json` returns the
  manifest, including timings, status, outputs, exclusion reasons and artifact path.
- `--skill` selects a compiled-in council or a project `.midas/skills/<name>/SKILL.md`.
  Project skills use a strict TOML header and Markdown body. Replacing a built-in requires
  an explicit name in the trusted policy's `[agents.review] allow_skill_overrides`.
  See the [CLI guide](../../cli/README.md#read-only-councils-and-reviews) for examples and schema.

#### Decisions

- Nested calls inherit `MIDAS_AGENT_PERMISSION`. Missing or unknown parent permissions cap
  the child at read-only. Even a confirmed full parent cannot authorize a nested full launch.
- Reap Unix leaders after group cleanup to prevent PID reuse. Linux also kills the direct child
  on parent death. Detached descendants still need the Phase 4 resource boundary.
- The fingerprint is a backstop. Concurrent edits invalidate results regardless of author.
  Include metadata for ignored root `.env`, `.env.local` and `midas.local.toml` without reading
  secrets. Limit non-Git snapshots to 4,096 entries to bound accidental home-directory scans.
- Cap review input at 1 MiB to reject oversized diffs before calling a reviewer. Warn and
  record `review.dirty` because the reviewer can see edits absent from the committed diff.
- Trusted policy (including primary fallback) authorizes project overrides. Warn on shadowing.
  Keep branch skills out of job gates. Use explicit task mappings so prose edits cannot reroute lenses.
- Preserve member I/O errors and other reports in the manifest. Interrupts exit 130 for shell
  callers. Dry runs use placeholder paths and a null artifact directory so they need no home.
- Each saved council or review prunes completed runs older than 30 days to limit retention of
  private prompts and diffs. Leave incomplete directories for diagnosis and jobs for acceptance.

### Phase 3: durable jobs (built)

See the [job guide](../../cli/README.md#durable-local-jobs) for brief and output schemas,
examples and recovery steps. All seven commands support `--json`.

- `midas job start` reuses or creates the worktree through `midas flow`, refuses a
  writing job in the primary checkout, records the manifest and brief, and streams the log.
- On finish: snapshot the patch, compare changes to the allowed paths, run the verification
  profile and review gate, and stop at "ready for review".
- A missing auth prerequisite ends as `blocked: auth` with evidence, not a stall.
- A limited writing job checkpoints and writes a handoff brief. It is resumed with `midas job
  resume`, not silently re-run elsewhere.
- `midas job accept` records the outcome against an exact commit.

#### Decisions

- Enable the workspace SQLx SQLite feature. It bundles SQLite for a self-contained CLI and
  reuses the existing Tokio runtime dependency. Schema v1 uses `PRAGMA user_version` and
  transactions for jobs, attempts, patch hashes, events and outcomes. Defer task tables to Phase 6.
- Matt, 2026-12-16, answer review #6 and #8. Never expire anything a job needs to
  resume. After 30 days from the last job update, expire accepted and rejected outcomes,
  including accepted jobs of closed tasks. Keep the task summary, brief, generation,
  job ID and dependencies. Protect open, claimed and review work through both
  `tasks.job_id` and the job's saved task ID. A stopped attempt releases the former.
  Treat failed, cancelled and interrupted jobs as abandoned only when their task has
  closed or been removed. Standalone stops can still resume. A missing checkout alone
  proves nothing. Preserve auth and quota stops, running jobs, busy owners and pending
  reviews. Backfill stores independent briefs.
- Run maintenance on starts, resumes, decisions, queue additions and context previews.
  Exercise each trigger through the CLI with aged jobs. Remove eligible SQL history
  transactionally. Schema v4 records directories pending deletion so a crash or filesystem
  failure can be retried without guessing which directories are safe. No daemon or
  checkout removal.
- Answer review #4 and #7. Check both agent depth variables at the shared cleanup
  entry point. Nested previews skip retention. If a job directory cannot be inspected or
  locked safely, warn with its ID and leave that job for a later pass. Other jobs and
  expired symbols still commit. Database failures roll back the whole transaction.
- SQLite is authoritative. A per-job OS lock protects each writer through export. Inspection
  repairs missing or torn JSONL from ordered SQL events. A running row without an owner becomes
  interrupted, so recovery works after a crash without probing or signalling saved PIDs.
- Explicitly unlock `owner.lock` when the guard drops. A child forked on another thread can
  keep the same `flock` alive until exec if the parent only closes its descriptor. Recovery,
  preview and retention probes must stay nonblocking and respect live owners.
- `status [ID]`, `logs ID` and `report ID` use machine-local history independent of the repo
  so a removed worktree never prevents inspection.
- Start with `--goal TEXT` and optional repeatable `--allow GLOB`, strict JSON, or an
  offline label with `SWA-123 --brief FILE` or `SWA-123 --goal TEXT --allow GLOB`. The SWA
  ID is metadata only. A writing brief requires explicit allowed paths and a named base verify
  profile (default `default`) so omissions cannot silently skip gates. Read-only jobs can run
  without a profile when no default exists. Globs are repo-relative, `*` stays in a component,
  `**` crosses directories and a trailing slash includes the subtree.
- Default to the current branch unless the brief or `--branch` selects another. Check Git and flow
  instances first, including any configured sibling clones in preference order.
  Reuse a clean checkout or use flow's local worktree and slot primitives without fetching,
  creating data branches or pulling env. A worktree lock excludes competing jobs.
- Run in the foreground with Phase 1 admission and sandbox flags, rechecking full confirmation.
  Jobs never nest, retry or cross quota reserves automatically. Stream both pipes into the log,
  retaining bounded tails for diagnostics. Auth evidence and limits stop the attempt with a handoff.
- Pin policy commands and review requirements by trunk SHA from the primary repo before launch.
  Run the named commands in order with the policy timeout. The shell runs trusted commands in
  the job tree, so build scripts there still need human trust. Stop on failure or mutation.
- Leave work uncommitted for human inspection. A private Git index produces a binary patch and
  tree ID relative to the clean starting HEAD without disturbing staging. Include nonignored new
  files, deletions and both sides of renames in scope. Count staged-only paths too.
- Required review reuses Phase 2 admission, read-only execution, integrity checks and the 1 MiB
  limit. Exclude the writer and caller. Send the saved patch and brief without project skills.
  Require a final `MIDAS_REVIEW: PASS` line because process success alone says nothing about
  findings. Keep the review under its attempt so council pruning cannot erase job evidence.
- Resume only stopped jobs. Verify the saved repository, branch, HEAD and checkpoint, then load
  current trunk policy and request full confirmation again if needed. Preserve each attempt and
  save its report for the next. Phase 7 supplies a bounded summary to the writer. A missing checkpoint after a crash is captured on explicit resume.
  Keep the provider unless `--agent` changes it and exclude all contributors from the review gate.
- Cancel via a per-attempt request observed by the owning supervisor. Only that process signals
  its own child groups, so cancellation cannot hit a recycled PID or a later attempt.
- Accept only once, against the full branch-tip SHA. For writes the human commit must have the
  verified tree and the original HEAD as its sole parent. Read-only acceptance uses original HEAD.
  Rejection with a reason records the current tip even after human edits. Use the primary
  repo's refs so recording the outcome still works after removing the linked worktree.
- Treat missing agent or reviewer authentication as a job blocker too. Check the
  reviewer’s local usage evidence before launching and preserve failure evidence from commands.
  A staged edit with no net patch cannot pass a writing job because there is no tree to accept.
- Test fixtures pin their project roots or profiles so a temporary directory inside another
  checkout cannot inherit that checkout’s policy or redirect sync writes.

- Review #1, #2 and #13. Pin the project-relative manifest on start and resume. Only primary
  and XDG local config can route a job. Fingerprint ignored root and project env/config metadata
  without reading secrets, refuse changes through resume, check scope before verification and
  check for mutation between commands. Even in-scope builds run outside the agent sandbox.
- Review #4, #5 and #9. Completed gates win a late stop race. A reasoned rejection can record
  any current tip so human edits cannot strand the job. Auth-like test output is a failure hint,
  since arbitrary tests cannot establish provider authentication state.
- Review #6 and #10. Route before allocating a checkout. Auth and quota blocks remain durable
  resumable attempts. Use absolute ordered local `[jobs] sibling_clones` including the invoking
  primary so global config cannot redirect unrelated repositories. Put the worker first for Midian.
- Review #3 and #11. Use attempt-local Git objects with the repo as a read-only alternate to
  avoid loose objects in the checkout. After inspecting unexpected edits, explicitly resume a
  stopped writing job with `--adopt-changes`. Save a tree-named patch and event in that attempt,
  keeping the original evidence. Branch, HEAD, protected inputs and all gates still apply.
- Review #7, #8 and #12. Hold a common-dir file lock across the flow registry read and save
  for every caller. Retry writer admission for 250 ms around brief inspections and flag missing
  exports in SQL-backed listings. Stop output pumps at the drain deadline so late bytes cannot
  cross transcript sections.

### Phase 4: resources only for active work (built)

- Each job is a transient systemd user unit in `midas.slice` with `MemoryHigh` and `MemoryMax`,
  plus a slice-wide cap. Limits are memory budgets, not job counts, so parallel jobs are fine.
- Heavy steps (`heavy = true` profiles) go through a queue.
- `midas dev` previews that sit idle stop unless pinned. Cleanup runs on handoff.
- Without systemd, jobs run as plain process groups with a warning.

#### Decisions

- Use synchronous `systemd-run --user --scope` for the writer, independent reviewer and each
  heavy command. Scopes inherit stdin, cwd, PATH and the CLI environment without copying
  secrets onto argv. Disable systemd argument expansion so shell commands reach the shell intact.
  Light verification remains a supervised process group. Memory controls provide no sandbox.
- Use the smaller shared/local value for each memory setting. Default to one quarter of RAM per
  step and half for the slice (assume 16 GiB if unknown). Default high to 75% of max and clamp
  high ≤ max ≤ slice. Keep Phase 1 `max_parallel_jobs` parseable with a warning, never enforce it.
- Review #2 and #4. Use dedicated `midas-p<bytes>.slice` children of `midas.slice` so equal
  policies share a cap and a tighter one cannot squeeze live jobs. Serialize changes and restore
  the child to infinity after its last running job, including crash recovery. Never change the parent.
  Record names and random labels before launch. Stop owned scopes only after preview handoff
  so inherited previews survive between steps in both modes. Other detached scope members may
  also persist until handoff.
- Review #3 and #5. Allow five seconds for scope stop and ten for the client. Keep failed
  units available for a Result probe before stopping them so an observed OOM reaches the reason.
  Stop errors produce warnings and a cleanup-warning event without replacing command results.
- Review #6, #7 and #15. Immediately release a successful owner probe. Crash inspection marks
  interrupted without waiting on a preview lease. Resume waits up to five seconds for pending
  teardown to avoid racing an old preview. Test both contended leases and failed manager stops.
- Review #14. Disable manager access when `MIDAS_NO_SYSTEMD` is set, including recovery.
  Sandboxes default to this switch and opt into fakes explicitly. Keep the disposable
  real-manager test ignored because it needs user units and cgroup delegation.
- Answer review, offline fixtures. Start every integration CLI through one offline PATH,
  including piped output, proxy and nested previews. Check the three Unix service shims
  by absolute path before launch. A missing execute bit can otherwise reach an installed CLI.
- A private, exclusive launch marker distinguishes manager failure from a real command exit.
  Warn and use the existing process-group runner only when setup fails before work starts.
  A timeout, interrupt or failed work command never triggers replay.
- One advisory lock per state directory covers a heavy profile including all its commands.
  The OS releases it on exit. Poll every 75 ms for cancellation, recheck the tree on admission,
  and start command timeouts only then. No FIFO guarantee or resident queue process. The shared
  flow lock protects registration so unrelated branches can start concurrently.
- Use a 30-minute monotonic preview timeout so a break is harmless but an abandoned session
  frees its resources. Count watch events, matched proxy connections and, on Linux, established
  connections on declared ports sampled once per second. Ignore noisy logs. Override with
  `midas dev --idle-seconds N`, start pinned with `--pin`, or use `midas dev --pin-running` and
  `midas dev --unpin-running` for the current project's live sessions. Unpin resets the timer.
- Store private per-session labels and live locks under `previews/` in the state directory.
  Inherit job ID and attempt from job commands or use `midas dev --job ID` in that checkout.
  A shared lease and stop marker let handoff wait up to five seconds for the attached
  supervisors, including pinned ones. Leave independent sessions alone. Unix inherited
  supervisors move out of the launching process group to reap their own children. Loss of the
  job owner also stops previews. Recheck the tree after shutdown because an exit hook may
  have changed it. No daemon, PID recovery or separate GC command is needed.
- `--kill-ports` now asks a live matching preview to release its declared port. A port, cwd or
  executable alone cannot prove ownership. Refuse unregistered listeners. Keep process leaders
  unreaped through the final Unix group signal and forget them immediately after reaping.
- Exercise SIGINT and abrupt death through a disposable midas-owned supervisor. The fake
  verifies its direct parent before signalling. Fake user units and two overlapping jobs with
  different pinned policies test cleanup and slice isolation without touching the user manager.

- Review #11. Read complete registry snapshots without a lock. Bound edits to a two-second
  lock wait and publish by rename so a stalled writer cannot block readers or expose partial JSON.
- Review #12. On failed registration remove the clean checkout first, then compare and delete
  only a newly created branch still at its starting SHA and not checked out elsewhere.
- Review #18. Reject explicit high above max within either file. Still clamp across files and
  slice limits so a valid tighter local maximum can safely override a shared high.

- Review #1, #9 and #15. Auto-pin human sessions with one notice when neither a registered
  proxy nor an observable Linux app port exists. A tunnel alone says nothing about browsing.
  Log the stop reason before teardown. If registration fails, warn and run untracked unless
  the user explicitly required a job attachment. Test a live TCP connection across idle expiry.
- Review #8 and #10. Give helpers 150 ms after TERM on leader exit while holding the leader
  unreaped. Direct owners to release busy ports manually because a PID cannot prove ownership.
- Review #13. Offload route reads and preview touches to blocking workers. Coalesce touches
  per host and owner for 500 ms. Prune abandoned sessions only after registration completed
  and the lock is free so cleanup cannot race startup.
- Review #16 and #17. Use explicit live-session flags to leave process names available.
  Distinguish tunnel shutdown from timeout so Ctrl-C never promises to start more processes.

### Phase 5: subscription budget (built)

- `midas budget`: per plan, each window's use, reset time, unused allowance, and reserve.
- Admission: refuse a projected crossing of a premium reserve and count in-flight jobs
  so parallel work does not double-spend the same headroom.
- Backfill: `midas job queue` holds low-priority work (reviews, test writing, second opinions).
  When a window will reset with a lot unused and the machine is idle, queued work runs on that
  plan. Background work never eats a reserve.
- Record per-job usage from each CLI's own JSON output where it exists; mark the rest unknown.
- Optional `midas agent status --refresh` to run the Omarchy collectors.

#### Decisions

- Request Claude, Grok and agy JSON and Codex JSONL only for jobs and their required reviews.
  Extract Claude's result and prefer Codex's final-message file over the last agent message.
  Preserve each call's provider counts and cache fields across attempts. Report unknown when
  incomplete because account deltas include unrelated work. Grok and agy advertise JSON in
  local help. Accept their final result, text or response fields and known numeric usage shapes,
  leaving tool messages out of approval decisions. Keep a bounded 4 MiB buffer for single
  result objects and stream progress to the job log.
- Only explicit `agent status --refresh` runs enabled Omarchy collectors with `--force` and
  a six-second deadline each. Use returned data for that display, warn on failure and fall back
  to the cache. Let Omarchy own its files so inspection never rewrites account data.

- Estimate five percentage points of each applicable window per provider call because
  subscriptions have no stable token conversion. Serialize the fresh check and SQLite publication
  of starts, resumes and required reviewers. Count live calls and completions awaiting refresh,
  conservatively including every model window for an unknown default. Group by provider across
  repos so a local plan nickname cannot hide concurrent use. Crash recovery releases unfinished reservations.
- Refuse projected crossings of a reserve or a lower policy hard limit for all jobs, including
  explicit provider choices, so terminal and unattended launches agree. Exactly reaching the
  boundary is allowed. Missing or stale data warns for foreground work, with known limits still
  enforced. Display unused separately from available after policy and outstanding estimates,
  with epoch seconds in JSON and UTC timestamps in human output.

- SQLite v2 stores pending briefs by primary checkout and project. Freeze the branch and brief
  at enqueue, then resolve policy again at dispatch. Default to read-only, permit explicit scoped
  writes and refuse full access because a timer cannot confirm. Keep the ordinary job gates.
- `job queue run-due` runs the oldest eligible item on a strictly eligible provider. Require the
  longest applicable resets in the next six hours with at least 30% unused. Reserve five more points beyond
  the five-point estimate in every applicable window to buffer estimation error. Required reviewers
  need the same margin and fresh limits but can be on a different reset schedule. Do not infer
  a due model when the CLI default is unknown. Never use stale, incomplete or expired snapshots.
- Require no running jobs and Linux MemAvailable of at least 2 GiB and 20% of RAM to leave
  space for interactive work. Defer when memory is unknown. Recheck under the admission lock.
  Run one item per invocation and serialize runners to avoid bursts. No daemon or installed timer.
- Delete the queue item in the job-start transaction to prevent crash replay. Resume a stopped
  item explicitly as foreground work. Require a limits fetch newer than that provider's last
  completed job before further backfill so consecutive timer ticks cannot spend one snapshot twice.
  See the [CLI guide](../../cli/README.md#subscription-budget-and-backfill) for the unit examples.
- Keep account switching out of this phase because collector windows identify providers and
  local plan labels do not reliably distinguish accounts.

- Review #5, #6, #10 and #13. Validate the adapter flags and mark structured invocations
  explicitly, including inside scopes. Stream stderr and verification output, then append the
  decoded writer answer so provider metadata stays out of the log. Classify quota and sign-in
  failures from the decoded message. A provider error stops both writers and reviewers even
  on exit zero, since an error payload can contain a misleading approval line.

- Review #8 and #12. Lock the destination before Git starts. Check slot availability early
  and allocate under the registry lock only after checkout, so a slow hook cannot block other
  branches and pruning cannot discard a pending slot. Roll back on registration conflicts.
  Remove stale per-PID temporary files under that same writer lock to tolerate PID reuse.

- Review #1. Require every longest applicable window (including ties) and any window of unknown
  duration to be due. A short session reset alone would spend weekly quota. Keep the margin on
  all windows and the separate reviewer rule.
- Review #3 and #4. Probe owner locks under admission before budgeting or checking idleness.
  Recover abandoned attempts through the normal inspection path. Record each returned call's
  finish time in the job document and count it as pending until a strictly newer dated fetch.
  Equal-second timestamps cannot establish ordering. Read live and pending estimates in one SQL
  query across attempts to avoid a gap or duplicate count during completion. Undated snapshots
  cannot reconcile past calls and retain the foreground warning.

- Review #2 and #11. Preserve invalid entries for inspection and removal. Return IDs and
  reasons for skipped items and continue only while the failed item's row still exists. Its
  deletion proves publication even if exporting the new job subsequently fails.
- Review #7 and #9. Recheck idleness and due windows under admission before checkout allocation,
  then again after checkout (Phase 6 review #9). Require one-minute Linux load
  below 75% of available CPUs as a cheap indication of spare capacity. Defer on unknown load.
  Debug builds can read fixture proc files so tests are independent of host pressure.

### Phase 6: tasks and claims (built)

See the [task guide](../../cli/README.md#local-tasks-and-claims) for the CLI and JSON contract.

- `midas task ready --json`: open tasks with no unresolved blocker and no live claim.
- Claims are one SQLite transaction with a lease, a heartbeat, and a generation number, so a
  crashed worker's task comes back and a late result from a replaced worker is rejected.
- Linear Swarm owns the human backlog. Local tasks coordinate agent sub-work for a ticket.

#### Decisions

- Store tasks, edges and claims only in the private SQLite database (v3). Keep the brief
  alongside the task so work can run offline. One transaction can coordinate claims and jobs
  without touching the checkout or synchronizing a second backlog. Linked worktrees share one
  project key per relative project directory.
- Matt, 2026-12-16. Require an explicit offline `--swa SWA-123` for every task so each unit
  of work traces to the human backlog. JSON labels must agree. The only task insert is
  `task add`. Standalone jobs, queue snapshots and context previews create no task rows.
  Preserve older tasks and flag missing or invalid labels in `unlinked`, `show` and `ready`.
  Permit repair with `link` on open, unclaimed work so dependencies and IDs survive. Check
  the label before job setup and inside every claim transaction, including resume.
- Answer review #2, #3 and #8. List actionable repairs in `unlinked`, including blocked
  tasks. Omit live claims, busy supervisors, reviews and closed tasks. Keep the diagnostic
  in `show` but omit the repair command while editing is unavailable. Require `link --force`
  to correct an already valid label. Preserve the ID, dependencies and claim guards.
- Use numeric IDs. Accept goal text or a strict JSON brief,
  with repeatable `--blocked-by` and a later `block-on`. Only change edges on open unclaimed
  tasks so the worker's prerequisites stay stable. Serialize recursive cycle checks and writes
  with BEGIN IMMEDIATE, including all edges on add. Repeated edges are harmless.
- Share one ready view between selection and claim. Manual claims default to five minutes,
  adjustable from one second to one day. Check owner and generation on every
  heartbeat, release or close. Keep the generation across expiry and release to fence even a
  replacement with the same name. Use the SQLite clock under the lock so no cleanup daemon is
  needed. Reject nested agent mutations to keep control with the supervisor.

- `job start --task ID` uses the saved brief. Branch and verification overrides follow existing
  job rules. An unscoped task defaults to read-only so a goal alone is runnable without granting
  writes. Keep backfill separate because it snapshots a brief and may wait past a claim's expiry.
- Check readiness early, then claim in the job-start transaction, including on resume. This
  avoids holding a lease during setup and prevents failed SQL publication from stranding it.
  Keep the project key and generation with the job. Renew a 60-second lease every five seconds
  on a separate connection so a blocked provider, verification queue or cleanup cannot starve it.
  On confirmed claim loss interrupt the owned child and reject the result. Manual tokens cannot
  modify a supervisor's claim.
- Move to durable `review` at verified handoff so a human can take longer than the lease without
  releasing duplicate work or unblocking dependents. Commit acceptance and closure together.
  Rejection reopens the task. Failed, cancelled or interrupted attempts release their own claim.
  Check generation and job identity on these writes, including recovery. A late success becomes
  a failed job with evidence and cannot replace a newer worker's result.

- Review #1. Permit reasoned rejection with revision `unknown` when Git cannot resolve the
  tip and no SHA was supplied. Discarded checkouts must not strand review. Acceptance still
  requires the verified tip, tree and parent.
- Review #2, #3 and #10. Expiry permits takeover. Until a replacement or dependency edit
  fences the worker, matching tokens can renew or finish after suspend. Retry database errors
  on a fresh connection for up to one lease since confirmation. A zero-row update proves loss
  immediately. Test late handoff, transient errors, review edits, blocked and closed resumes,
  and recovery of a still-live lease through inspection after supervisor death.

- Review #4 and #9. Hold the destination lock through checkout, recheck backfill readiness
  under global admission after Git hooks and claim in the publication transaction. Before SQL
  commit, roll back the exclusive job directory, clean new checkout, exact registry entry
  and unchanged new ref on failure. Preserve reused branches and published work even if
  exporting the manifest fails. This keeps slow hooks out of the global lock.

- Review #5, #7 and #11. Keep coordination offline. Show invalid briefs with a reason, refuse
  claims and allow removal. `unblock ID BLOCKER` removes one edge. `remove ID` abandons open
  unclaimed work only after dependents are disconnected explicitly, so nothing becomes
  complete by accident. Index blocker lookups for that guard.
- Review #6. Persist project aliases in SQLite, recognizing legacy keys across all configured
  siblings. Refuse conflicting populated graphs and name missing paths. Use Git directory
  device, inode and birth time where available to survive renames without writing to Git.
  Fall back to canonical paths elsewhere. Cross-filesystem moves require care.
- Review #8. Apply the index and alias table additively on v3. Opening an older store migrates
  forward even for listings. Advise upgrading midas on unsupported versions. Released 0.10
  does not open this DB, and previously built development binaries cannot gain this diagnostic.

### Phase 7: context and outcome learning (built)

See [context and outcome learning](../../cli/README.md#context-and-outcome-learning) for
budget semantics, job integration and metric definitions.

```sh
midas context 4 --budget 1200
midas context J18f9a2b3c4d5e6f01a2b --budget 2500 --json
midas context SWA-123 --goal "Refactor the parser" --allow cli/src/
midas job start --task 4 --no-context
midas stats --by agent,category --json
midas agent explain -p "Refactor the parser" --json
```

#### Decisions

- `context ID` accepts any local task state, a saved job ID or `SWA-123 --goal TEXT [--allow GLOB]`.
  Task and Swarm requests use committed HEAD. Job files use the original base SHA and conventions
  use its pinned policy SHA so deleting a linked checkout does not change the evidence.
  Use the embedded registry at the manifest pin and the check command’s applicability predicate.
  Rank eight titles by goal words and stack relevance.
- Matt, 2026-12-16. Apply the same 30-day retention to derived blob facts, keeping
  the 4,096-entry cap. Date insertions so hits remain read-only. Give undated v3 entries
  a full window from migration. Git can rebuild facts, and saved attempt context lives
  with the job, so eviction cannot break resume.
- Review #5 and #6. Shortlist only paths matching scope or goal words. Show matching
  declarations, splitting camelCase, in up to 64 source files of at most 64 KiB. Batch-read
  missing Git blobs locally. Previews initialize the local store and may register task aliases.
  Keep the latest 4,096 sets of sorted identifiers by blob ID on insertion. Show up to 12 paths
  with stable lexical ties. Omit symlinks, env and personal config, uncommitted changes and file
  bodies. This favors inexpensive offline hints over a language server.
- Use eight recent finished attempts plus the most recent checks, attaching human decisions
  only to final attempts. Match task ID first, otherwise use the job and same-repository,
  same-project SWA history. Never inspect live owners or replay an agent transcript here.
- Estimate tokens as UTF-8 bytes divided by four rounded up. Default to 2,500 and reserve
  one byte for the stdout newline. Share capacity among sections, redistributing spare bytes
  and cutting at character boundaries. Tiny budgets under 26 tokens favor the goal.
  Count the rendered text, excluding JSON metadata and escaping.

- Review #1, #2, #7 and #8. Always pass the previous stop reason, failed commands with
  exit codes and writer answer on resume as untrusted evidence, bounded separately at
  1,536 estimated tokens. Keep the full prior report on disk. Persist `--no-context` across
  backfill and resumes for optional hints. Writer hints omit the goal and contract already
  present in the JSON brief. Warn per unavailable section and continue if saving
  `attempt-N/context.md` fails. Reviewers keep independent inputs.

- Matt, 2026-12-16. Scope outcomes to the task project key so linked checkouts share
  evidence and unrelated repositories cannot change each other’s rankings. Save the key
  on every new job, including backfill. Read legacy task keys first, then match keyless jobs
  by primary checkout and relative project. Ignore unattributed rows. Report the project
  path in stats and explain. Read-only lookups never register aliases.
- Answer review #1, #5, #8 and #9. Read all configured job keys before registration.
  Schema v5 records retired keys in the same transaction as alias changes. Keep one
  populated task graph and reject multiple graphs, including pre-alias databases.
  Stats and learning follow retired keys even for jobs published after the merge.
  When a checkout identity changes, recover a key only if the primary path and relative
  project match a saved job and its policy commit exists locally. A new path with a new
  identity has no such evidence. Apply the same check to job-only keys already orphaned
  by a v4 merge. Exclude keys still owned by another alias or graph. Reads can show the
  recovered history before the next registration persists the mapping.
  Warn and skip unavailable siblings on read-only lookups,
  while registration still requires the configured checkouts.
- `stats --by agent,category` reads this project’s retained non-running jobs through a read-only
  connection without migrations or recovery. Attribute each job to its final writer and
  original goal category, classifying legacy goals on read. Count verification failures and
  scope drift against each attempt’s writer, even when another writer finishes the job.
  For accepted jobs sum recorded attempt durations and cumulative writer plus reviewer
  input/output once per job, then
  average over acceptances. Do not add cache subcounts twice. Return null without a denominator
  or for token averages with any unmetered acceptance, and show metered coverage.

- Matt, 2026-12-16. Limit fit to 30 days of explicit verdicts, including for protected jobs,
  so projects with long-lived tasks have the same learning window. Retain the smooth
  weighting from review #3 and #4. Ten was the half-weight point. A hard minimum would
  hide small per-project samples and introduce a jump. One decision can move fit by at
  most 2.28 percentage points, limiting noise without discarding scarce observations.
  Exclude mixed writers and rejections with unknown revision from learning. Keep them in stats.
  Compare each writer’s acceptance rate with the pooled rate for that category. Add the
  difference times `0.25 × n / (n + 10)` to the prior and clamp to 0–1. Ten decisions give
  half the maximum weight. A single sampled writer stays at its prior. Explain both rates.
  Use the same calculation in one-shot runs, job writer routing and backfill. Reviewers and
  councils retain static fit because job decisions do not rate their review quality.
  Leave eligibility, permission, forced selection, fallback and quota checks intact.
  Missing history is normal. Warn and use priors if history cannot be read.

- Allocate separate shares to the goal and scope so long prose cannot hide allowed paths.
  An absent manifest is valid for a standalone preview. Jobs always have a pinned policy,
  so report an unreadable policy instead of silently assuming another stack or standard.

- Review #9. Preserve explicit takeover after expiry. Refuse removal or dependency edits
  while a supervisor holds the job lock. Check inside the write transaction without waiting.
- Review #10. Exercise learned backfill, file and attempt limits, older checks, six-section
  budgets, live task edits and read-only access during writes on schema versions 1–3.
- Review #11 declined. The pinned toolchain passed `cargo fmt --check` on the unmodified
  Phase 7 tree at `3aaee48`. No formatting-only correction was needed.
- Review #12 declined. Treat the private state directory as trusted by its owner. SQLx 0.8
  opens SQLite by pathname without an option for `SQLITE_OPEN_NOFOLLOW`. A separate file
  check cannot make that open atomic. Keep the existing symlink rejection and accept the
  remaining race with a process that can already replace the database in that directory.

## Ported, changed, dropped

| air feature | In midas |
| --- | --- |
| Strategies, classification, pacing, `--explain --json`, `--second-opinion`, `--exclude` | Ported (Phase 1) |
| Usage files from Omarchy | Read cached snapshots by default. Only `agent status --refresh` runs collectors |
| Headless `-p` with fallback | Ported with the narrow fallback rules above |
| Recursion guard | Ported as `MIDAS_AGENT_DEPTH`; also honors `AI_ROUTER_DEPTH` |
| `auto_permissions` (bypass by default) | Replaced by permission profiles |
| `~/.config/ai-router/config.toml` | Replaced by `midas.toml [agents]` + `midas.local.toml` |
| UI/design routing | New `ui_design` category where codex leads |
| Councils and SKILL.md skills | Built-in and project council skills (Phase 2) |
| History (`history.jsonl`) | Replaced by the job store (Phase 3) |
| Interactive mode (exec into the CLI's TUI) | Dropped. Run the CLI directly |
| LLM-assisted routing | Dropped. It spent a model call to pick a model, and ran on `--explain` |
| `extra_args` | Dropped. It carried bypass flags onto restricted runs |
| "Short prompt means quick task" heuristic | Dropped. It misrouted short engineering prompts |
| Omarchy default-agent tie-break, account switching | Deferred until collectors identify accounts reliably |

## air bugs fixed in Phase 1

| Bug | Fix | Test |
| --- | --- | --- |
| Bypass permissions by default | Profiles mapped to real flags; ceiling from the base branch | `restricted_profiles_never_carry_a_bypass_flag`, `run_enforces_the_permission_ceiling_and_the_recursion_guard` |
| Config fails open | Strict parsing of both files | `shared_config_fails_closed`, `local_parses_and_fails_closed`, `bad_config_is_an_error_everywhere` |
| Fallback on any "quota"/"401" text | Phrase-level signal from the error tail only | `test_output_is_not_a_limit_signal`, `run_does_not_fall_back_on_ordinary_failures` |
| Fallback after a timeout or onto a dirty tree | Never after a timeout; never once the tree changed | `never_fallback_after_a_timeout_or_an_interrupt`, `run_does_not_fall_back_once_the_tree_changed` |
| Timeout leaves grandchildren | Process-group kill | `a_timeout_kills_the_whole_process_group`, `run_kills_a_hung_agent_and_never_retries_it` |
| Disabled agent chosen in recovery | Recovery only among usable agents | `recovery_never_selects_a_disabled_agent` |
| E2BIG on large prompts | stdin or prompt file | `a_large_prompt_never_rides_in_argv` |
| "Monthly (30-day)" read as one day | Explicit counts parsed first | `window_durations_parse_explicit_counts_before_keywords` |
| Stale limits treated as fresh | Freshness from the limits' fetch time; stale data penalized | `freshness_uses_the_limits_fetch_time_not_updated_at`, `stale_limits_do_not_mask_an_auth_problem`, `stale_usage_is_penalized_and_earns_no_pacing_bonus` |
| "fix the current … bug" routed as web work | Real web phrases only; bug-fix rule; prompt-only intent | `a_bug_fix_mentioning_current_is_engineering_work`, `piped_context_does_not_supply_intent_keywords` |
| "Fable Weekly" blocks all of claude | Model-scoped windows; move to a fallback model | `a_model_window_blocks_the_model_not_the_cli` |
| `--model` carried to other providers | `--model` needs `--agent`; each agent uses its own model | `a_forced_agent_must_be_installed_and_enabled` |
| `--explain` could launch a model call | No LLM routing | `explain_routes_on_quota_and_launches_nothing` |
| Codex hangs on an open stdin | stdin is the prompt or closed | `stdin_is_closed_when_there_is_no_prompt_to_pipe` |
| A test that depends on `CLAUDECODE` | Environment passed explicitly; tests clear it | `caller_detection_reads_only_the_given_env` |

Phase 2 covers exit codes, synthesis size, skill shadowing and bounded parallelism in
`cli/tests/agent_cli/council.rs`. Thin history is replaced in Phase 3.

## Open questions for Matt

All three questions were resolved on 2026-12-16. The Phase 6 decisions cover required
Swarm links. Phases 3 and 7 cover retention, and Phase 7 covers repository-scoped fit.

## Retiring air

Pending a separate release and Matt's approval. The new commands cover headless runs,
reviews and councils. Both tools honor the recursion guard. No shim or machine migration
is part of this build.

1. After release, verify installed adapters and plan data on the target desktop.
2. Update the global agent instructions, then use a temporary `air` shim pointing users to
   the equivalent midas commands.
3. After confirming the cutover, retire the shim and archive the Python router.

## Known limits

- agy is excluded from read-only runs. Its headless plan and sandbox modes do not reliably enforce read-only access.
- A rate-limit phrase printed by a test at the very end of an agent's error output could still
  trigger fallback, but only if the working tree is also unchanged.
- In a repo with no `origin/HEAD` and no separate primary checkout, the trunk name comes from the
  working tree.
- The process-group kill is Unix. On Windows the tree is killed with `taskkill /T /F`.

- Agent flags and tree fingerprints are backstops. Trusted verification commands can execute
  branch code. Process groups alone cannot contain detached descendants. Real systemd testing
  requires an isolated user manager and remains opt-in.
- Backfill relies on Linux memory and load data, collector snapshots and fixed percentage
  estimates. Interactive usage and provider accounting can differ. A failed rollback leaves
  a warning when the checkout is dirty or the branch tip has changed.
- Claims, sibling aliases and the queue are local to one state directory. No distributed
  locking or Linear updates occur. Keep sibling paths current and upgrade DB clients together.
- Context needs local Git objects and an embedded standard. It scans a bounded shortlist,
  misses some declarations and ignores working changes. A byte estimate cannot predict exact
  provider tokenization. No external index, remote fetch or provider call fills those gaps.
- Timing covers recorded attempt work. Abrupt death can leave an incomplete duration.
  Unreported tokens stay unknown. Learning reflects selected single-writer decisions and
  gives no causal estimate of model quality.
