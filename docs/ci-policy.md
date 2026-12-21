# Web-first CI policy

Adopted for the Zutfen forks under [Zutfen-LLC/create#57](https://github.com/Zutfen-LLC/create/issues/57).
Zutfen Create is a browser-hosted product today; standalone desktop apps are a possible future
product, not a current release target. These are **public** repositories, so public PR/main CI
runs on **standard GitHub-hosted runners only**. The upstream `artcraft-k8s-main` cluster label
is selected only when the repository variable `CLUSTER_RUNNERS` is exactly `true`; it must
never be set here (no private self-hosted fleet for untrusted public jobs).

## Tiers

| Tier | Trigger | What runs |
|---|---|---|
| 1 — Web-first PR/main | Every PR and main push | Hosted Linux gate (`gate`): fmt/lint/layers, wasm32 check, doctests, dependency-aware test shards, corpus samples, GPU lavapipe shard; `test (without heif)` when the change reaches `photocraft-io`; conservative `web` build + wasm size gate (`packaging/web/package.sh`); `web-first aggregate` check over the applicable legs. Governance: docs, house-rules, ast-grep, packaging-lint, SonarCloud. |
| 2 — Extended | Nightly schedule (`ci.yml` 03:11 UTC cold build + full sweep) or explicit `workflow_dispatch` inputs (`full_sweep`, fuzz, perf comparisons) | Full Linux suite, every corpus file, fuzz targets, performance comparisons with exact-output checks. |
| 3 — Native desktop | Explicit on-demand only | Windows gate leg in `ci.yml` (dispatch `ci.yml` with `desktop: true`); `nightly-macos.yml`, `freebsd.yml`, `nix.yml`, `windows-arm64.yml`, `perf-nightly.yml` (native macOS perf) by `workflow_dispatch` (`gh workflow run <file>`). No schedules, no push/PR paths. |

Path selection widens for unknown/shared/dependency paths or if the diff cannot be determined.
Only a successful selector with valid outputs can authorize a documentation-only web skip on a
PR. A selector failure is allowed only when the required widened coverage succeeds: Linux gate
and web package, plus the HEIF-less codec leg off schedule. A valid Linux exclusion can skip the
HEIF-less leg only on a PR and only when it names `photocraft-io`; `none` means no exclusions. The nightly schedule
explicitly skips selection, web packaging, HEIF-less tests and git-sources; the Linux gate
(including its wasm32 check) remains required. Missing results, cancellation and unexpected skips are not a pass.

The `web-first aggregate` job uses `!cancelled()` as its only job condition. It evaluates
failed/skipped dependencies without implicit `success()` filtering; a cancelled workflow
cancels the check instead of letting an `always()` verdict continue.
GitHub can treat a conditionally skipped job as passing for merge protection; PR label changes
are therefore not CI triggers. Use explicit dispatch on the intended ref instead of `full-ci`:
`gh workflow run ci.yml --ref <branch> -f full_sweep=true` for the extended sweep, or
`gh workflow run ci.yml --ref <branch> -f desktop=true` for the Windows gate.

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
- The nightly `ci.yml` schedule does not run the `web` job (select-platforms is skipped on
  schedules, as before this policy); the Tier 1 gate's wasm32 check still runs nightly.
- Windows/macOS-only behaviour (printing, native file paths, installers) is qualified only
  when a maintainer opts in via Tier 3.
