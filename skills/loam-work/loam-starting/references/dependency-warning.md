# Targeted-run dependency warning

Used by `loam::starting` when a targeted task has an unmet dependency outside the target set.

If a targeted task has an unmet dependency **outside the target set**, STOP and tell the user:

```text
Dependency warning for targeted run:

  Tx — <title> cannot run yet.
    Unmet dependency: Ty — <title> [status: current status]
    Ty is not in your target set (T?, T?, ...).

Options:
  a) Add Ty to the target set and run it first
  b) Run Tx anyway (skip the dependency check — use only if you know Ty's output is already correct)
  c) Cancel and run /loam::starting plans/<slug>.md without a filter to run tasks in order
```

Wait for the user's choice before proceeding.
