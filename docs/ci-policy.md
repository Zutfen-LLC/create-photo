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
| 1 — Web-first PR/main | Every PR and main push | Hosted Linux gate (`gate`): fmt/lint/layers, wasm32 check, doctests, dependency-aware test shards, corpus samples, GPU lavapipe shard; `test (without heif)` when the change reaches `photocraft-io`; path-aware `web` build + wasm size gate (`packaging/web/package.sh`) when web-relevant files change. Governance: docs, house-rules, ast-grep, packaging-lint, SonarCloud. |
| 2 — Extended | Nightly schedule (`ci.yml` 03:11 UTC cold build + full sweep, `perf-nightly.yml`) or explicit `workflow_dispatch` inputs (`full_sweep`, fuzz, perf comparisons) | Full Linux suite, every corpus file, fuzz targets, performance comparisons with exact-output checks. |
| 3 — Native desktop | Explicit on-demand only | Windows gate leg in `ci.yml` (add the `full-ci` label to a PR, or dispatch `ci.yml` with `desktop: true`); `nightly-macos.yml`, `freebsd.yml`, `nix.yml`, `windows-arm64.yml` by `workflow_dispatch` (`gh workflow run <file>`). No schedules, no push/PR paths. |

Path selection fails safe: if `select platforms` fails, its outputs are empty, the Linux gate
tests everything and `test (without heif)` runs. Unknown or shared-file changes therefore get
more testing, never less.

## Suspended distribution

No automatic native release, nightly publication, signing, notarization or upstream service
notification runs on this fork:

- `release.yml`: nightly dry-run schedule and push-to-`release` builds removed. Preserved
  manual paths: `workflow_dispatch` and the published-release Flatpak step. Either needs
  separate maintainer authorization for a future desktop release.
- `nightly.yml`: schedule removed; the job is also repository-guarded to `storytold/photocraft`.
- `nightly-dispatch.yml` / `nightly-sign.yml`: dispatch-only and repository/branch-guarded;
  skipped here. Preserved for a future authorized desktop release.
- `notify-services.yml`: job guarded to `storytold/photocraft`; skipped here.

Implementations are preserved verbatim apart from triggers/guards above, so re-enabling is a
small, reviewable trigger change — not a rewrite.

## Runners, caches, artifacts

- Current labels: `ubuntu-24.04` / `ubuntu-latest` (hosted). Intended: unchanged. The
  `artcraft-k8s-main` branch of each runner expression is inert unless `CLUSTER_RUNNERS=true`.
- Gate shard archives are transient inter-job artifacts uploaded/downloaded by the shared
  gate workflow; consumers still depend on them, so they are not disabled.
- Performance evidence uploads in `ci.yml` carry `retention-days: 7`. Fuzz crash artifacts
  (failure-only) keep the default retention. No cross-repository cleanup is performed.

## Required checks (maintainer action)

Neither fork currently has branch protection or rulesets on `main`, so no check is yet
non-bypassable in GitHub settings. Recommended required checks for a maintainer ruleset
(names as reported by hosted runs): `gate (ubuntu-24.04)` legs — `lint (ubuntu-24.04)`,
`build (ubuntu-24.04)`, `test shard 1 (ubuntu-24.04)` … `test shard 4 (ubuntu-24.04)` —
plus `web build and wasm size gate` and `test (without heif)` where scheduled by path
selection. This policy does not change branch protection.

## Known limitations

- Deferring desktop gates does not fix native defects: the 19 headless Wayland
  window/focus/GPU-viewport failures and the suspected straight-alpha full-suite flake from
  [create#54](https://github.com/Zutfen-LLC/create/issues/54) remain open for
  supported-environment classification. Shared-engine coverage stays in Tier 1.
- The nightly `ci.yml` schedule does not run the `web` job (select-platforms is skipped on
  schedules, as before this policy); the Tier 1 gate's wasm32 check still runs nightly.
- Windows/macOS-only behaviour (printing, native file paths, installers) is qualified only
  when a maintainer opts in via Tier 3.
