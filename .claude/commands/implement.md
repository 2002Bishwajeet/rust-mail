---
description: Work agent-ready issues in dependency order: implement → simplify → check + review → PR → land on green CI, until the deadline
argument-hint: <issue#|epic#…> [--dry] [--loop] [--max N] [--until <time>]
---
Run the rust-mail agent harness on: $ARGUMENTS

0. Set up the run. Write the deadline to `.harness/deadline` (from `--until`, e.g. `--until 07:30` → that time today or tomorrow, ISO with offset; default 8 hours from now) and print `scripts/harness/clock.sh`. Write the owner checklist issue number (the open issue labelled `owner`) to `.harness/owner-issue`. Run `scripts/harness/cleanup.sh` (worktrees, merged branches, the shared cargo target dir past 40 GB, old evidence). Then `git pull --ff-only`.
1. Run `node scripts/harness/select.mjs <issue numbers> --json` and print `issue | title | size | area | ready/skip reason`.
2. If `--dry` was given, or nothing is ready, stop here.
3. Build the run: the ready rows, plus each row skipped for "open PR #n" with `pr` and `branch` added (`gh pr view <n> --json url,headRefName`), plus every row "waiting on …" whose dependencies are all in this run (repeat until stable). Cap at `--max N` (default 20), lowest Size first. Run the saved workflow `implement-epic` (or `scriptPath: .claude/workflows/implement-epic.js`) with args `{ "issues": <rows as select.mjs printed them>, "repoRoot": "<absolute path of this checkout>", "deadline": "<contents of .harness/deadline>", "epic": <the epic number from the arguments, if one was given> }`. Invoking this command is the owner's opt-in to that workflow.
4. When it finishes, append its report to `.harness/runs/<date>.md` as `issue | result`, and print it.
5. With `--loop`: go back to step 0 (keep the same deadline) until select.mjs reports nothing ready and no `agent-harness` PR is open, or `scripts/harness/clock.sh` exits 3, or three issues in a row failed in the last wave, or `main` is red (`gh run list -b main -L 1 --json conclusion`). Then write the morning report and exit:
   - `docs/reports/<date>-run.md` (committed through a small PR that merges via merge-guard like any other): for every issue in the run, what was built (crates, files, tests added), merged PR or why not, gate and CI results, and an honest verdict, **worth it / partly / not worth it**, with the reason; spike findings and the recommendation each one makes; measured numbers (RSS, build times, sync and search timings); follow-ups filed and whether they were scheduled; any tech debt you saw that no issue covers (file it as an issue without `agent-ready`); harness problems (agents that died, flaky checks, wasted rounds) with a suggested fix; and what to decide or review first.
   - Post a short version with a link to that file as a comment on the owner checklist issue, run `scripts/harness/report-problem.sh` for anything that needs the owner, and `yantra notify "rust-mail run finished: <n> merged, <m> blocked"`.

Never push to `main` directly or edit other issues' bodies. Check `git status` in this checkout before and after each wave; if it changed outside `.harness/`, an agent wrote outside its worktree: stop and report it.
