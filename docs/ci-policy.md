# Web-first CI policy

Adopted for the Zutfen forks under [Zutfen-LLC/create#57](https://github.com/Zutfen-LLC/create/issues/57).
Zutfen Create is a browser-hosted product today; standalone desktop apps are a possible future
product, not a current release target. These are **public** repositories, so public PR/main CI
runs on **standard GitHub-hosted runners only**. The upstream `artcraft-k8s-main` cluster label
is selected only when the repository variable `CLUSTER_RUNNERS` is exactly `true`; it must
never be set here (no private self-hosted fleet for untrusted public jobs).

## CI lanes

| Lane | Trigger | Scope and check |
|---|---|---|
| Draft fast feedback (2–5 min objective) | Draft opened, synchronized, reopened or converted back to draft; `ci.yml` dispatch with `fast_feedback=true` | Exact-integration Git scope and selector/aggregate/workflow regressions. CI changes run workflow lint. Supported localized native changes run focused Cargo library tests; localized web source may run a bounded wasm32 check; web inputs also run static packaging/subpath checks. Shared or unmodeled inputs explicitly defer unsupported coverage. Rust fmt remains in the applicable paths. `fast feedback (informational)` is not merge qualification. The required-name PR verdict deliberately fails on a draft instead of ending `skipped`. Other governance workflows retain their existing triggers. |
| Merge qualification (10–15 min objective) | Ready opened, synchronized, reopened or marked ready, including transitions without changing the head; `main` pushes | Native gate and applicable optimized web package. `ci-qualification.yml` alone publishes the literal `web-first aggregate` for PR events. It checks all applicable job results, the tested checkout, its exact merge parents and the live open/ready PR. Main stays in `ci.yml` with its existing workflow ID and prerequisite job names; main and extended checks use `extended CI aggregate`, which cannot qualify a PR. The applicable optimized ZIP is verified with pinned fonts/notices and booted under a representative subpath in Chrome. |
| Extended / release qualification | Schedule, or dispatch `ci.yml` on an explicitly approved exact candidate ref with `cold_full=true` | Full Linux gate, cold native and WASM compilation (no target-cache restore), optimized font-equipped package, size/integrity. Dispatch without `cold_full` runs full coverage but permits the normal build cache; it is not a cold release witness. The schedule and manual runs use `extended CI aggregate`, never the PR check name. No publishing. |
| Desktop (on demand, unchanged) | Explicit on-demand only | Windows gate leg in `ci.yml` (dispatch `ci.yml` with `desktop: true`); `nightly-macos.yml`, `freebsd.yml`, `nix.yml`, `windows-arm64.yml`, `perf-nightly.yml` (native macOS perf) by `workflow_dispatch` (`gh workflow run <file>`). No schedules, no push/PR paths. |

A ready PR and a main push still use the inherited native archive/build, lint and test jobs.
An exact allowlist of human prose and selector/verdict test logic may omit **only** the optimized
web build on a PR. Both endpoints of renames, deletions, and unusual filenames are classified using
NUL-delimited Git name/status records with rename detection disabled. Both the PR-wide merge-base
comparison and the tested integration diff must support the reduction. Changes to workflow YAML,
runner/toolchain/cache inputs, build-read docs, dependencies and unmodeled paths widen coverage.
Localized Rust edits retain the existing dependency-aware native path. An unverifiable, malformed
or empty comparison cannot qualify a merge. Main, schedules and full dispatches do not narrow.

The verdict job's sole condition is `!cancelled()`: it evaluates failed/skipped dependencies without
implicit `success()` filtering, and cancellation prevents a pass. A failed selector can qualify only
through widened checks; missing/contradictory scope, unexpected skips, missing jobs and stale PR
identities fail closed. Labels create no CI verdict. PR transitions and pushes share a per-PR
concurrency key; other events have independent run IDs. Do not treat a prior candidate's result as
proof for a later head or base.

An explicitly approved release witness requires the actual candidate commit, an exact-source
successful cold-full run, and package integrity/size evidence. A successful dispatch, a dependency
cache hit, or an optimized PR package by itself is not authority to publish or stage.

## Suspended distribution

No automatic native release, nightly publication, signing, notarization or upstream service
notification runs on this fork:

- `release.yml` and `nightly-sign.yml` are dispatch-only. Native release, signing and
  Flatpak OCI publishing require both repository variable `NATIVE_RELEASE_ENABLED=true` and
  dispatch input `authorize_native_release: true`. Leave the variable unset on this fork.
  Ordinary dispatch starts none of those jobs, even if a version or OCI tag is supplied.
  The signer also retains its upstream-repository and signer-branch restrictions.
- `nightly.yml` is dispatch-only and guarded to `storytold/photocraft`. The
  `nightly-dispatch.yml` relay retains its upstream-only `workflow_run` guard and cannot
  dispatch a signer from this fork.
- `notify-services.yml`: job guarded to `storytold/photocraft`; skipped here.

Implementations are preserved verbatim apart from triggers/guards above, so re-enabling is a
small, separately authorized change — not a rewrite.

## Runners, caches, artifacts

- Current labels: `ubuntu-24.04` / `ubuntu-latest` (hosted). Intended: unchanged. The
  `artcraft-k8s-main` branch of each runner expression is inert unless `CLUSTER_RUNNERS=true`.
- Gate shard archives are transient inter-job artifacts uploaded/downloaded by the shared
  gate workflow; consumers still depend on them, so they are not disabled.
- Performance evidence uploads (`ci.yml` comparisons, `perf-nightly.yml` results/baseline)
  carry `retention-days: 7`. Fuzz crash artifacts (failure-only) keep the default retention.
  No cross-repository cleanup is performed.

## Required checks (maintainer action)

Neither fork currently has branch protection or rulesets on `main`, so no check is yet
non-bypassable in GitHub settings. Recommended required check for a maintainer ruleset:
`web-first aggregate` (the stable name; it internally requires the gate, web and heif-less
legs whenever they are applicable, so shard counts can change without renaming the check).
For redundancy, the underlying leg names as reported by hosted runs are
`gate / lint (ubuntu-24.04)`, `gate / build (ubuntu-24.04)`,
`gate / test 1/4 (ubuntu-24.04)` … `gate / test 4/4 (ubuntu-24.04)`,
`gate / gate (ubuntu-24.04)`, `web build and wasm size gate`, `test (without heif)`.
This policy does not change branch protection.

## Known limitations

- Deferring desktop gates does not fix native defects: the 19 headless Wayland
  window/focus/GPU-viewport failures and the suspected straight-alpha full-suite flake from
  [create#54](https://github.com/Zutfen-LLC/create/issues/54) remain open for
  supported-environment classification. Shared-engine coverage stays in Tier 1.
- The nightly `ci.yml` schedule requires optimized web packaging and the full native gate.
  The scheduled exceptions remain git-sources and HEIF-less tests; a cold-full manual candidate
  includes those checks. Photo ready PRs still use `wasm-opt` without `--converge`; cold/full
  qualification uses `--converge` and packages the served fonts.
- Windows/macOS-only behaviour (printing, native file paths, installers) is qualified only
  when a maintainer opts in via Tier 3.

## Timing baseline and remaining work

Three prior successful runs (50715924291, 50814404268 and 50828997108) took 50.6–55.9 min
end-to-end (145.0–176.8 runner-min), with browser jobs 18.5–23.6 min and about 3.7 GiB/run
of transient shard archives. Main 50828997108 took 50.9 min, including a `--converge` build;
its first optimized compile stage was 12m17s, separate from subsequent optimization/packaging.
These runs are not a controlled warm/cold pair. Neither latency target is assumed from this baseline.

No compiled or optimized output cache was added. Draft routing avoids those builds completely;
ready and cold/full targets still depend on the measured native and WASM bottlenecks. No standalone
browser interaction test is claimed by package generation. Compare exact-head hosted timings and
package evidence in the review before treating either lane as qualified.

### Qualification boundaries

`converted_to_draft` supersedes a PR run even when its source SHA is unchanged.
Historical checks remain accessible; neither a historical green check nor an
informational success is evidence that a current revision is open and ready.
Provider check updates are asynchronous. No ruleset or branch protection is
configured by this workflow change. An informational timeout explicitly defers
that compile/test leg to ready qualification; it is not a passing build claim.
No new cross-run compiled WASM or optimized artifact cache is introduced.

`ci-qualification.yml` is generated from the allowlisted `ci.yml` jobs with
read-only permissions and PR-only triggers. After changing those jobs, run
`python3 scripts/ci-generate-pr-workflow.py`; both verdict paths check for drift.

Qualification-only docs control (successor); do not merge this probe.
