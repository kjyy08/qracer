# Reading evidence bundles

Evidence stays in `<evidence_root>/<session ID>/` and `cleanup` does not delete it (default `$QRACER_HOME/evidence`, change with `prepare --evidence-dir`).

```
steps.jsonl        one line per step: seq, time, target, op, request, generation, result, input_class, input_path, fallback_reason, conditions, artifacts, diagnostics, detail (the act response detail)
snapshots/0001.json
shots/0001.png
shots/0001.json    screenshot metadata: id, width, height, scale, window, taken_at, generation
recordings/        only when recorded: review.mp4 (or review.partial.mp4), timeline.jsonl, summary.json
summary.json       written at sealing
manifest.json      [{path, bytes, sha256}]
```

- The qracer build that produced the bundle is the top-level `producer.version` in the first `prepare` line (the build of the daemon that handled the session). If it is missing, the bundle was produced by an earlier build. Do not guess from install times.
- A session opened with a feature map records the map's absolute path (`root`) and content hash (`sha256`) in `request.feature_map` of the `prepare` line. Editing the map during the session does not change it.
- A session opened with a profile or sandbox records the chosen sandbox `{id, profile, ownership}` in `request.sandbox` of the first `prepare` line, so copy it into the report as is (it is also recorded for failed `prepare` attempts, and template variables never go into this field).

## `summary.json`

Read the three states separately; never merge them into a single "success" in a report.

| Field | Values | Meaning |
|---|---|---|
| `returned` | `all` · `partial` · `none` | Did the steps return normally? |
| `conditions` | `met` · `unmet` · `not_checked` | Did the checked conditions hold? `not_checked` if nothing was checked |
| `evidence` | `complete` · `partial` · `missing` | Were all intended artifacts kept? Missing ones are listed in `missing` with reasons |

- `counts` tallies `returned`, `unsupported` (unsupported or no permission), `skipped` (not run because of the no-focus rules) and `failed` separately. Skipped and unsupported steps are not counted as success. `privacy_applied` is the number of steps to which masking rules were applied.
- The hashes in `manifest.json` only show that files did not change after sealing. They do not prove that the screen content is true.

## Screenshots

- If the image is identical to the previous `shot` (same SHA-256), the result and metadata get `unchanged_since: sN`. In the report, distinguish whether the screen did not change or the image is stale.
- If no new frame arrives or the image is black, a `stale` note and the reason are recorded. Identical pixels are not evidence of the current screen.

## Latency and safety aggregation

Every recorded session step in `steps.jsonl` carries monotonic phase durations in `detail.timing_ms` (and monotonic delivery milestones `delivery.*_mono_ms` for `act`/`act_batch`), matching the CLI reply identically (including error replies in `error.details.timing_ms`). Pre-record refusals rejected before a step is created—such as `shot` refused during a protected interval (`reason: "protected_interval"`), closed/unknown session errors, or `wait --after` validation refusals—append no `steps.jsonl` row. Aggregate one or more bundles or an evidence root directory with:

```sh
qracer evidence stats <bundle-or-root...> --json
```

This reports per-surface and per-op `p50_ms`/`p95_ms`/`p99_ms`, `tps`, verdict/effect distributions, `observation_uncertain` rate, non-interference guard metrics, system capture indicator counts, and manifest integrity verification.
