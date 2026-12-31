# First-open coverage reports

Two checkable reports record the GV100 first-open emulation:

| Report | Generator |
|---|---|
| `reports/gv100-engine-callback-survey.json` | `python3 tools/check_gpu_engine_live_binary.py SURVEY` |
| `reports/first-open-coverage.json` | `python3 tools/first_open_coverage.py` |

Both accept `--check`, which regenerates the report from the inputs and compares it with the
checked-in file. It reports reproducibility, not completeness: a survey with timed-out or
failed jobs can still be reproducible, and `SURVEY --check` exits nonzero for an incomplete
run unless `--allow-incomplete` is given. A callback is complete only when every instance the
spine expects ran and returned a status; a timed-out worker returns no record, so its callback
progress and earlier-callback context are unknown.

The reports are planning evidence from instruction emulation of the stock object, not hardware
evidence. Callback-level comparison against hardware trace windows is outside this
contribution; the coverage report shows segment-map lines as map candidates only.

`analysis/closed-driver-580/first-open-integration-plan.md` is a record of the plan and is not
updated. For current counts and the ranking, read the two reports, or run
`python3 tools/first_open_coverage.py --markdown`.
