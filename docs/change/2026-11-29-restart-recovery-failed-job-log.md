# Restart recovery Failed Jobs get a log

Issue [#200](https://github.com/gregwebs/tiny-desk-splitter/issues/200) is the
explicit residual of
[Stale job cancellation records a Failed Job](2026-11-27-stale-job-cancellation-failed-job.md):
restart/shutdown recovery (`run::recover_failed`) commits a Failed Job row per
stale accepted Job Run but wrote no per-job log, so `/jobs/{id}/log` answered
"Log file not found." for every row recovery produced — while the Jobs page
linked each of them to that page.

## Change

Recovery now writes the same synthesized log shape as cancellation, after its
terminal transaction commits:

```text
stale *_started_at (owning process gone)
              │
    run::recover_failed(RecoveryReason, log dir)
              │
   ONE TX: lifecycle failure cols +
       event + Failed Job row ──▶ job id
              │
   write <job log dir>/<job id>.log:
       reason message + what became of
       the captured output, if any
```

- `jobs::run::recover_failed` takes `RecoveryReason` and
  `log_dir: Option<&Path>`, and after `commit_failure_tx` returns the Failed
  Job id writes the synthesized log. Writing strictly after the commit is what
  keeps a rolled-back recovery (a rejected `*_error` event) from leaving an
  orphan `<id>.log`.
- `lifecycle::fail_in_progress_jobs` threads both through to all three kinds
  (download, split, archive). `log_dir` stays a plain `Option<&Path>`:
  recovery is still allowed to run without a log directory, in which case it
  records the Failed Job row only, exactly as before.
- `bin/concert_web.rs` passes them from the two call sites it already owns:
  `RecoveryReason::Restarted` with `jobs::job_log_dir(&cli.workdir)` at startup
  (before `JobConfig` exists), and `RecoveryReason::Shutdown` with
  `state.jobs.log_dir()` at graceful shutdown. Both log directories resolve to
  the same `<workdir>/log/job` that `/jobs/{id}/log` reads.

### The reason became a value

The reason was a bare `&str` (`"server restarted"` / `"server shutdown"`)
produced at each call site. It is now `jobs::run::RecoveryReason`, because the
two reasons differ in more than wording — they name different fates for the
output the interrupted run had captured:

| Reason | message | what became of the captured output |
|---|---|---|
| `Restarted` | `server restarted` | a download's or split's temp file is orphaned in the log directory — the process died without unwinding it |
| `Shutdown` | `server shutdown` | discarded — `cancel_all` aborted the run task, and dropping the task dropped its `NamedTempFile` |

That distinction is not cosmetic: the issue's proposed wording ("its temp
output is orphaned in the log directory") is only true for the restart path. At
shutdown the output is deleted by the abort, so a log telling the operator to
look for an orphan temp file would send them after a file that cannot exist.
`RecoveryReason::no_output_reason` maps each to its sentence.

### One shape, four reasons

The cancellation-only `CancelLogReason` / `CancellationLog` /
`persist_cancellation_log` triple became `NoOutputReason` / `NoOutputLog` /
`persist_no_output_log`, parameterized by the failure message:

| Terminal outcome | message | reason sentence |
|---|---|---|
| won running cancellation | `cancelled by user` | the cancellation aborted the run before it persisted the output it had captured |
| stale cancellation | `cancelled by user` | the process that accepted the run is gone, so the output it captured cannot be shown |
| restart recovery | `server restarted` | the process that accepted the run is gone, so any output it captured survives only as an orphaned temp file in this Job Run's log directory |
| shutdown recovery | `server shutdown` | shutdown aborted the run before it persisted the output it had captured |

"any output it captured" keeps the restart sentence true for archive, whose
`ArchiveRequest` exposes no log directory and therefore never captures output.

## Tests

The pre-change reproduction is the one the issue describes: a recovery Failed
Job's `/jobs/{id}/log` rendered "Log file not found." because
`persist_no_output_log` had no recovery caller. The tests below pin the new
behaviour, each aimed at a defect the others would not catch:

- `lifecycle::tests::restart_recovery_writes_a_log_for_every_kind` — download,
  split, and archive each get `<job id>.log` containing the reason, the
  "No execution output" marker, the recovery reason sentence, the job name, and
  the concert id. All three kinds are covered because the log directory is
  optional per kind and both non-default implementations
  (`DownloadRequest`/`SplitRequest`) plus the default (`ArchiveRequest`) take
  the same recovery path.
- `lifecycle::tests::shutdown_recovery_log_explains_the_aborted_output` — a
  `RecoveryReason::Shutdown` recovery records `server shutdown` and says the
  abort discarded the output, and must *not* claim an orphan temp file exists.
- `lifecycle::tests::recovery_is_transactional_per_kind` — with a
  trigger-rejected `split_error` event, the split row's rollback leaves no
  Failed Job row *and* no orphan log; the committed download row's log is the
  only file in the directory.
- `web::handlers::tests::job_log_renders_the_log_a_restart_recovery_wrote` —
  drives `fail_in_progress_jobs` on a real `AppState`, then renders
  `/jobs/{id}/log`: the page shows `server restarted`, the reason sentence, and
  not "Log file not found.".
- The existing `restart_recovery_marks_stale_download_split_and_archive_jobs_failed`
  and `recovery_does_not_re_fail_an_already_committed_success` pass `None` and
  keep proving recovery records the same Failed Job rows without a log
  directory.

## Manual verification

Both call sites were checked end-to-end against a real `concert-web` process, not
just through `fail_in_progress_jobs`:

- **Startup** — copied the Playwright e2e fixture (`e2e/.fixture/`) to a scratch
  dir, set `split_started_at` on one concert and `archive_started_at` on another
  directly in its copy of the DB, then started
  `target/debug/concert-web --db test.db --workdir . --port 43205`. The startup
  log reported "marked 0 stale download(s), 1 stale split(s), and 1 stale
  archive(s) as failed on startup", `<workdir>/log/job/` held a `2.log` (split)
  and a `3.log` (archive), and `GET /jobs/2/log` + `GET /jobs/3/log` rendered
  `server restarted` plus the orphaned-temp-file sentence instead of "Log file
  not found.".
- **Shutdown** — a scratch fixture whose concert had no downloaded media, with a
  fake `yt-dlp` on `PATH` that sleeps for a minute, `POST
  /concerts/1/download` to start a real download Job Run, then `SIGINT` to the
  server process. The log reported "cancelled 1 running job(s) during shutdown"
  and "marked 1 download(s), 0 split(s), and 0 archive(s) as failed on
  shutdown"; `log/job/2.log` contained `server shutdown` and "shutdown aborted
  the run before it persisted the output it had captured", and the concert's
  `download_errors_json` recorded `server shutdown`.

  Note for re-running this: a background job started from a non-interactive
  shell inherits an ignored `SIGINT`, so `nohup`/`&` will not exercise the
  graceful path. Spawn the server from `python3 subprocess.Popen(...)`
  (which restores default signal dispositions) and call
  `proc.send_signal(signal.SIGINT)`.

### Gates

- `just lint` (fmt-check + clippy + shellcheck + ts-check + ts-lint) — clean.
- `cargo nextest run -p concert-tracker` — 737 passed.
- `cargo nextest run --tests` (whole workspace) — 985 passed.
- `just test-hurl` — 14 files / 299 requests succeeded.
- `npx playwright test` — 173 passed. No spec covers restart/shutdown recovery
  yet, so this is regression coverage of the surrounding app rather than of
  this change; a spec that seeds a stale `split_started_at`, restarts the
  server, and asserts the Jobs page's log link renders content would be the
  first automated coverage of the startup path as a whole.

Sandbox note for the next change here: builds compiled from scratch all session
because kache's store `/var/tmp/kache` is root-owned `0700` (kache reports "cache
index could not be opened", then "Caching is disabled"), and the shared
`/mnt/kache-remote/artifacts` it would read from is empty (36 KB). Running with
`KACHE_CACHE_DIR=/var/tmp/kache-claude` makes the store usable (`kache doctor`
passes its Store DB / access checks), at the cost of copies instead of hardlinks
since the store and the build tree are on different mounts. The checkout's own
virtiofs mount also sits at ~99% full (`df` reports stale numbers until a write
flushes them), and two builds did fail with real `No space left on device`
errors before the artifacts were cleared.

## Scope notes

- The CLI `reset-in-progress` escape hatch is untouched: it clears `*_started_at`
  flags directly, records no Failed Job, and takes no log directory, so it still
  writes nothing.
- The log write happens while `fail_in_progress_jobs`'s caller holds the db
  mutex — the same accepted trade-off documented for the cancellation log
  (bounded, one small file into a directory the process already creates for
  every Job Run, strictly after the commit). A write failure is
  `tracing::warn!` and continue: the Failed Job row is the durable record.
- A recovered archive row's log is new content, but archive run-task failures
  still have no captured-output log (`ArchiveRequest::log_dir` defaults to
  `None`). That asymmetry predates this change and is not addressed here.
