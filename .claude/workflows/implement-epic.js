export const meta = {
  name: 'implement-epic',
  description: 'Implement → check (gate script + review) → fix → PR → land on green CI, for rust-mail issues in dependency order, until a deadline',
  whenToUse: 'Run via /implement; args = { issues: [{number,title,size,area?,model?,effort?,dependsOn?,pr?,branch?}], repoRoot, deadline }',
  phases: [
    { title: 'Implement', detail: 'one worktree per issue, 2 at a time; model/effort follow Size' },
    { title: 'Simplify', detail: 'M/L or large diffs: a fresh agent removes duplication, over-engineering and comment noise' },
    { title: 'Check', detail: 'scripts/gate.sh decides; a fresh reviewer reads the diff for M/L issues; blockers and should-fix both fixed; 2 fix rounds' },
    { title: 'Publish', detail: 'PR on pass, STOP comment + blocked label otherwise', model: 'haiku' },
    { title: 'Land', detail: 'merge-guard waits for CI, land agent reads screenshots + diff, squash-merge; CI fix rounds' },
  ],
}

const REPO = '2002Bishwajeet/rust-mail'
const MAX_FIX_ROUNDS = 2
const MAX_CI_ROUNDS = 2
const MAX_FAILS_IN_A_ROW = 3
const LANES = 3 // 16 GB machine: agents mostly think, and serial.sh runs one memory-capped (8 GB) build at a time
const { issues = [], repoRoot, deadline, epic } = args || {}

const EFFORT = { S: 'medium', M: 'high', L: 'xhigh' }
const UI_AREAS = /ui|app|render/

const NO_ATTRIBUTION = 'No attribution: no Co-Authored-By, no "Generated with Claude Code", no session links in commits, PR bodies or comments.'

const IMPL_SCHEMA = {
  type: 'object',
  properties: {
    status: { type: 'string', enum: ['done', 'stopped'] },
    worktreePath: { type: 'string', description: 'absolute path of the worktree you worked in (pwd)' },
    branch: { type: 'string' },
    summary: { type: 'string' },
    changedFiles: { type: 'array', items: { type: 'string' } },
    linesChanged: { type: 'number', description: 'insertions + deletions from git diff --shortstat origin/main...HEAD' },
    condition: { type: 'string', description: 'the STOP condition that matched, or "deadline", if stopped' },
    details: { type: 'string' },
  },
  required: ['status', 'worktreePath', 'branch', 'summary', 'changedFiles'],
}

const CHECK_SCHEMA = {
  type: 'object',
  properties: {
    gateJson: { type: 'string', description: 'contents of .harness/gate.json, verbatim' },
    gateFailures: { type: 'string', description: 'the FAIL blocks scripts/gate.sh printed, verbatim; empty if it passed' },
    extraChecks: {
      type: 'array',
      items: {
        type: 'object',
        properties: { command: { type: 'string' }, exitCode: { type: 'string' }, tail: { type: 'string' } },
        required: ['command', 'exitCode', 'tail'],
      },
      description: "the issue's Verification commands other than scripts/gate.sh",
    },
    unmetCriteria: { type: 'array', items: { type: 'string' }, description: 'acceptance boxes that are not met, each with the evidence' },
    ownerOnly: { type: 'array', items: { type: 'string' }, description: 'acceptance boxes only the owner can judge' },
    screenshots: { type: 'array', items: { type: 'string' }, description: 'absolute paths of screenshots you produced and looked at' },
  },
  required: ['gateJson', 'gateFailures', 'extraChecks', 'unmetCriteria'],
}

const REVIEW_SCHEMA = {
  type: 'object',
  properties: {
    findings: {
      type: 'array',
      items: {
        type: 'object',
        properties: {
          file: { type: 'string' },
          line: { type: 'number' },
          severity: { type: 'string', enum: ['blocker', 'should-fix'] },
          problem: { type: 'string', description: 'concrete failure: inputs/state → wrong result, or the spec/ADR rule broken' },
          fix: { type: 'string' },
        },
        required: ['file', 'severity', 'problem', 'fix'],
      },
    },
  },
  required: ['findings'],
}

const PUBLISH_SCHEMA = {
  type: 'object',
  properties: { result: { type: 'string', description: 'PR URL, or "stopped: <reason>"' } },
  required: ['result'],
}

const LAND_SCHEMA = {
  type: 'object',
  properties: {
    outcome: { type: 'string', enum: ['merged', 'ci-failed', 'held', 'rejected'] },
    pr: { type: 'string' },
    reason: { type: 'string', description: 'why not merged; for ci-failed, the failing job, step and the key error lines' },
  },
  required: ['outcome', 'reason'],
}

const slug = (t) => t.toLowerCase().replace(/[^a-z0-9]+/g, '-').replace(/^-|-$/g, '').slice(0, 40).replace(/-$/, '')
const cdInto = (impl) => `\`cd ${impl.worktreePath}\` first (if it no longer exists: \`git -C ${repoRoot} worktree add ${impl.worktreePath} ${impl.branch}\`, then cd)`
const CLOCK = `The run has a deadline: \`${repoRoot}/scripts/harness/clock.sh ${deadline || ''}\` prints the time left. Check it when you start and before any long step, and size your work to fit.`
const HEAVY = `Run cargo builds, tests and clippy only through \`scripts/harness/serial.sh <cmd> > /tmp/rm-<issue>-<step>.log 2>&1; echo exit=$?\` (machine-wide lock; the box has 16 GB), in the foreground with a 600000 ms timeout. Read \`tail -40\` of the log, plus \`grep -nE '^error|warning: unused|FAIL|panicked' <log> | head -40\` when it failed.`
const GATE = `\`scripts/harness/serial.sh scripts/gate.sh --changed\` is the local definition of done (fmt, clippy -D warnings, nextest and cargo-deny for the crates the branch touches, plus the diff guard); CI runs the full gate and UI checks on GitHub before merge. \`scripts/gate.sh -p <crate>\` is faster while iterating.`
const UI = `UI work is verified headlessly: GPUI/GPUI Kit test contexts for interaction, and for flows the GPUI Kit driver under a virtual display (\`xvfb-run -a -s '-screen 0 1280x800x24' env GPUI_KIT_DRIVER=stdin cargo run -p app --features driver < <script>\`, script ends with \`screenshot <path>.png\`). Save screenshots under \`evidence/<issue>/\` and open every one with the Read tool: blank, clipped, overlapping or wrong-looking output is a failure.`

// Skill routing: every issue gets the Rust and simplicity skills; UI issues add the design skills.
// The design skills are written for the web: apply their principles (hierarchy, spacing, motion, density,
// accessibility), not their CSS/React specifics. Missing files are skipped.
function skillsFor(issue) {
  const area = (issue.area || '').toLowerCase()
  const repo = (n) => `${repoRoot}/.claude/skills/${n}/SKILL.md`
  const s = [repo('rust-best-practices'), repo('rust-testing'), '~/.claude/skills/ponytail/SKILL.md']
  if (/imap|smtp|sync|mcp|fixture|engine/.test(area)) s.push(repo('rust-async-patterns'))
  if (UI_AREAS.test(area)) {
    s.push(repo('gpui-kit'), `${repo('gpui-kit-design-guides')} and docs/DESIGN.md (DESIGN.md wins where they differ)`, '~/.claude/skills/design-taste-frontend/SKILL.md (its app-screens guidance: apply the taste and anti-generic rules, not the web/CSS specifics)', '~/.claude/skills/emil-design-eng/SKILL.md', '~/.claude/skills/accessibility/SKILL.md')
  }
  return `Before writing code, read these skills and follow them where they don't contradict CLAUDE.md or the spec: ${s.map((p) => `\`${p}\``).join(', ')}.`
}

function implementPrompt(issue) {
  const branch = `agent/${issue.number}-${slug(issue.title)}`
  return `Implement GitHub issue #${issue.number} of ${REPO}: "${issue.title}".

You are in a fresh git worktree. Run \`pwd\`, then \`git fetch origin && git checkout -b ${branch} origin/main\`. ${CLOCK} If less than 20 minutes are left, return status "stopped" with condition "deadline" without starting.

Read the issue (\`gh issue view ${issue.number} -R ${REPO} --comments\`) and the docs/SPEC.md sections and ADRs it names. The issue's Goal and Acceptance criteria are the completion criteria; its STOP conditions are the only reasons to stop early. Prior art worth reading before writing a lot of code: docs/RESEARCH.md (Aviary, Overlook, himalaya are Apache/MIT and can be adapted with a THIRD_PARTY_NOTICES.md entry; meli is GPL and off limits).

${skillsFor(issue)}

Write tests first for logic, then the code. ${HEAVY} ${GATE} ${UI_AREAS.test((issue.area || '').toLowerCase()) ? UI : ''}

Work only inside this worktree, never in ${repoRoot} itself. Commit on the branch with conventional commits referencing #${issue.number}. ${NO_ATTRIBUTION} Don't push or open a PR; a later stage does. Before returning, run \`scripts/harness/serial.sh scripts/gate.sh --changed\` and make sure it passes, or say exactly what still fails.`
}

function simplifyPrompt(issue, impl) {
  return `Simplify the change for issue #${issue.number} of ${REPO}, branch ${impl.branch}. ${cdInto(impl)} and work only there. Don't invoke skills or spawn subagents.

Read \`git diff origin/main...HEAD\`, \`.claude/agents/comment-sicko.md\` and \`${repoRoot}/.claude/skills/rust-best-practices/SKILL.md\`. In the lines this branch added: delete comments that narrate code (keep only comment-sicko's exceptions; where a comment explained our own code, rename or extract instead), reuse existing helpers and types instead of near-copies (\`rg\` the repo), and cut what wasn't asked for: unused options and parameters, single-use traits or wrappers, needless clones and allocations, \`Box<dyn>\` where a generic or concrete type is enough, defensive code for impossible cases, dead code. Keep behaviour, tests, and anything the spec or ADRs require.
If you changed anything: ${HEAVY} run \`scripts/harness/serial.sh scripts/gate.sh --changed\`; if it fails and you can't fix it quickly, \`git checkout -- .\` to drop your edits. Commit passing edits as \`refactor: simplify #${issue.number}\`. ${NO_ATTRIBUTION} Don't push.
Return the implementer fields (status "done") with summary = what you removed, or "nothing to simplify".`
}

function checkPrompt(issue, impl) {
  return `Check issue #${issue.number} of ${REPO}, branch ${impl.branch}. ${cdInto(impl)} and work only there. Don't edit, commit or push.

1. Run \`scripts/harness/serial.sh scripts/gate.sh --changed > /tmp/rm-${issue.number}-gate.log 2>&1; echo exit=$?\` (600000 ms timeout, foreground). Copy \`.harness/gate.json\` verbatim into gateJson, and every FAIL block from the log verbatim into gateFailures.
2. Run the issue's \`## Verification\` commands other than \`scripts/gate.sh\` itself, in order (\`gh issue view ${issue.number} -R ${REPO}\`). ${HEAVY}
3. Go through each \`## Acceptance criteria\` box and decide from commands, tests and code whether it is met. List unmet ones with the evidence. Boxes only the owner can judge (taste, real accounts, real devices) go in ownerOnly.
${UI_AREAS.test((issue.area || '').toLowerCase()) ? `4. ${UI} List the screenshots you looked at.` : ''}
Implementer summary: ${impl.summary}`
}

function reviewPrompt(issue, impl) {
  return `Review issue #${issue.number} of ${REPO}, branch ${impl.branch}. ${cdInto(impl)}. Read-only: don't edit, build or test (a checker runs those in parallel).

Read the issue, the SPEC sections and ADRs it names, and \`git diff origin/main...HEAD\` with enough surrounding code to judge it. Report real problems only, each with a concrete failure: correctness bugs (wrong result, panic, race, unbounded memory, blocking I/O on the UI thread, lost or duplicated mail on reconnect/UIDVALIDITY change), spec or ADR violations (licence, engine depending on UI, credentials outside the keyring, remote content loaded by default), tests that don't test what they claim, acceptance criteria with no test, logic duplicated from elsewhere in the repo (\`rg\`), and comments that narrate code (one should-fix listing them). Formatting and naming taste are not findings. blocker = must fix before merge. Empty list if the diff is sound.
Implementer summary: ${impl.summary}`
}

function fixPrompt(issue, impl, check, review) {
  const findings = review?.findings || []
  const failedExtra = (check?.extraChecks || []).filter((c) => String(c.exitCode) !== '0')
  return `You implemented issue #${issue.number} of ${REPO} on branch ${impl.branch}. ${cdInto(impl)} and work only there. ${CLOCK}

Independent checks found these problems. Fix each one, should-fix findings included, within the issue's scope (files the fix forces are in scope). Add a test for each real bug. If you judge a review finding wrong, leave it and say why in your summary.

Gate failures:
${check?.gateFailures || '(none)'}

Other failed checks:
${failedExtra.map((c) => `$ ${c.command} (exit ${c.exitCode})\n${c.tail}`).join('\n\n') || '(none)'}

Unmet acceptance criteria:
${(check?.unmetCriteria || []).map((p) => `- ${p}`).join('\n') || '(none)'}

Review findings:
${findings.map((f) => `- [${f.severity}] ${f.file}${f.line ? `:${f.line}` : ''}: ${f.problem} → ${f.fix}`).join('\n') || '(none)'}

${HEAVY} Re-run \`scripts/harness/serial.sh scripts/gate.sh --changed\` before returning. Commit (\`fix: address checks on #${issue.number}\`). ${NO_ATTRIBUTION} Don't push. Return status "stopped" only if a STOP condition now applies.`
}

function publishPrompt(issue, impl, check, review) {
  if (impl.status === 'stopped') {
    return `Record a STOP for issue #${issue.number} of ${REPO}:
1. \`gh label create blocked --color B60205 --description "Agent hit a STOP condition; see last comment" -R ${REPO} 2>/dev/null || true\`
2. Comment on the issue (\`gh issue comment ${issue.number} -R ${REPO} --body-file <file>\`): the harness stopped; condition "${impl.condition || 'unspecified'}"; details: ${JSON.stringify(impl.details || impl.summary)}; branch \`${impl.branch}\`; gate failures: ${JSON.stringify(check?.gateFailures || '')}; unmet criteria: ${JSON.stringify(check?.unmetCriteria || [])}; open review findings: ${JSON.stringify((review?.findings || []).map((f) => `${f.file}: ${f.problem}`))}.
3. Unless the condition is "deadline": \`gh issue edit ${issue.number} -R ${REPO} --add-label blocked\`.
4. ${cdInto(impl)}; if \`git log origin/main..HEAD --oneline\` is non-empty, \`git push -u origin ${impl.branch}\`. Never push to main.
${NO_ATTRIBUTION} No PR. Return result "stopped: <condition>".`
  }
  const shouldFix = (review?.findings || []).filter((f) => f.severity === 'should-fix')
  return `Open the PR for issue #${issue.number} of ${REPO}. ${cdInto(impl)}.
1. \`gh label create agent-harness --color 5319E7 --description "PR opened by the agent harness" -R ${REPO} 2>/dev/null || true\`
2. \`git push -u origin ${impl.branch}\` (never to main).
3. Write the PR body to a file: first line \`Closes #${issue.number}\`; \`## Summary\` for a human reviewer (what changed and why, from the notes below); \`## Checks\` with the gate result as a table \`check | exit\` from the gate JSON and the other checks as \`command | exit\`; remaining should-fix notes as a list; owner-only items as unchecked \`- [ ]\` boxes. ${NO_ATTRIBUTION}
4. \`gh pr create -R ${REPO} --base main --head ${impl.branch} --label agent-harness --title ${JSON.stringify(`${issue.title} (#${issue.number})`)} --body-file <file>\`
5. Only if there are should-fix notes: open one follow-up issue \`gh issue create -R ${REPO} --title ${JSON.stringify(`Follow-up to #${issue.number}: review notes`)} --body-file <file>\` with \`## Goal\`, \`## Scope\`, \`## Acceptance criteria\` (one box per note), \`## Verification\` (\`scripts/gate.sh\`), \`## STOP conditions\` (none beyond CLAUDE.md) and \`## Metadata\` (Size: S, Depends on: #${issue.number}, Area: ${issue.area || 'engine'}). ${/^Follow-up to /.test(issue.title)
    ? 'This issue is itself a follow-up, so do not schedule the new one: no agent-ready label (the owner decides), which keeps a run from feeding itself.'
    : `Schedule it: add the \`agent-ready\` label, and attach it to the epic so the next wave picks it up: \`p=$(gh api repos/${REPO}/issues/${issue.number}/parent --jq .number 2>/dev/null || echo ${epic || ''})\`; if p is set, \`gh api -X POST repos/${REPO}/issues/$p/sub_issues -F sub_issue_id=$(gh api repos/${REPO}/issues/<new number> --jq .id)\`.`}
Don't merge or wait for CI. Return the PR URL.

Notes: ${JSON.stringify(impl.summary)}
Gate: ${JSON.stringify(check?.gateJson || '')}
Other checks: ${JSON.stringify(check?.extraChecks || [])}
Should-fix: ${JSON.stringify(shouldFix.map((f) => `${f.file}: ${f.problem}`))}
Owner-only: ${JSON.stringify(check?.ownerOnly || [])}`
}

function landPrompt(issue, impl, prUrl) {
  const ui = UI_AREAS.test((issue.area || '').toLowerCase())
  return `Land PR ${prUrl} (issue #${issue.number} of ${REPO}, branch ${impl.branch}). Work from ${repoRoot} for gh commands. Don't edit code. ${NO_ATTRIBUTION}

1. \`gh pr view ${prUrl} --json isDraft,labels,body\`. A draft or a \`hold\` label → outcome "held". If the body has attribution lines, remove them with \`gh pr edit --body-file\`. Unchecked owner-only boxes don't block: copy them as \`- [ ]\` lines into a comment on the owner checklist issue (\`cat ${repoRoot}/.harness/owner-issue\`), headed "From ${prUrl}".
2. \`scripts/harness/merge-guard.sh ${prUrl.split('/').pop()} > /tmp/rm-land-${issue.number}.log 2>&1; echo exit=$?\` in the foreground (600000 ms timeout; rerun once if it timed out with checks still running). Non-zero → outcome "ci-failed": find the failed run (\`gh pr checks ${prUrl}\`, \`gh run view <id> --log-failed | tail -80\`) and put the job, step and decisive error lines in reason.
3. ${ui ? `Screenshots: \`gh run download <run id of this PR's head> -n evidence -D /tmp/rm-land-${issue.number}\` and open every .png with Read. Each must show what the issue asks for, rendered properly. Missing, blank or wrong → outcome "rejected" with what is wrong.` : 'No screenshots for this issue.'}
4. Read \`gh pr diff ${prUrl}\`. Reject only for: files outside the issue's scope that the change doesn't need, an ADR or licence violation, committed secrets or credentials, or attribution lines. Taste is not a reason.
5. \`scripts/harness/merge-guard.sh ${prUrl.split('/').pop()} --merge\`. If GitHub says the branch is behind or conflicts, \`gh pr update-branch ${prUrl}\` and go back to step 2 (at most 3 times); a real conflict → outcome "ci-failed" with reason "merge conflict with main: <files>".
6. Once merged: \`git -C ${repoRoot} worktree remove --force ${impl.worktreePath} 2>/dev/null; git -C ${repoRoot} branch -D ${impl.branch} 2>/dev/null; git -C ${repoRoot} worktree prune; ${repoRoot}/scripts/harness/cleanup.sh > /dev/null 2>&1\`. Outcome "merged".`
}

function ciFixPrompt(issue, impl, prUrl, land) {
  return `CI or landing failed on PR ${prUrl} (issue #${issue.number} of ${REPO}, branch ${impl.branch}). ${cdInto(impl)}; \`git fetch origin && git checkout ${impl.branch} && git pull --ff-only\`. ${CLOCK}
Problem: ${land.reason}
Fix it within the issue's scope. For a merge conflict, \`git merge origin/main\` and keep both sides' intent. ${HEAVY} Run \`scripts/harness/serial.sh scripts/gate.sh --changed\`, commit (\`fix: CI for #${issue.number}\`), \`git push\`, and return. ${NO_ATTRIBUTION}`
}

async function land(issue, impl, prUrl, model, effort) {
  const tag = `#${issue.number}`
  const ui = UI_AREAS.test((issue.area || '').toLowerCase())
  for (let round = 0; ; round++) {
    const res = await agent(landPrompt(issue, impl, prUrl), {
      label: `land ${tag}${round ? ` (round ${round + 1})` : ''}`, phase: 'Land', schema: LAND_SCHEMA,
      model: ui ? 'opus' : 'sonnet', effort: 'medium',
    })
    if (!res) return 'land agent died'
    if (res.outcome === 'merged' || res.outcome === 'held') return `${res.outcome}: ${prUrl}${res.reason ? ` (${res.reason})` : ''}`
    if (round === MAX_CI_ROUNDS) return `not merged (${res.outcome}): ${prUrl}: ${res.reason}`
    log(`${tag}: ${res.outcome}: ${res.reason.slice(0, 160)}; CI fix round ${round + 1}`)
    const fixed = await agent(ciFixPrompt(issue, impl, prUrl, res), {
      label: `ci-fix ${tag} (round ${round + 1})`, phase: 'Land', schema: IMPL_SCHEMA, model, effort,
    })
    if (!fixed || fixed.status === 'stopped') return `not merged: ${prUrl}: CI fix stopped (${fixed?.condition || 'fixer died'})`
  }
}

async function runIssue(issue) {
  const tag = `#${issue.number}`
  const size = issue.size || 'M'
  const effort = issue.effort || EFFORT[size] || 'high'
  const model = issue.model || (size === 'S' ? 'sonnet' : 'opus')
  if (issue.pr) {
    const impl = { branch: issue.branch, worktreePath: `${repoRoot}/.claude/worktrees/land-${issue.number}` }
    const result = await land(issue, impl, issue.pr, model, effort)
    return { issue: issue.number, merged: result.startsWith('merged'), result }
  }
  let impl = await agent(implementPrompt(issue), {
    label: `implement ${tag}`, phase: 'Implement', schema: IMPL_SCHEMA, isolation: 'worktree', model, effort,
  })
  if (!impl) return { issue: issue.number, result: 'stopped: implementer died' }
  if (impl.status === 'stopped' && impl.condition === 'deadline') return { issue: issue.number, deadline: true, result: 'not started: deadline' }

  // Small, contained changes skip the simplifier and the reviewer: the gate script and the checker cover them.
  const wantsReview = size !== 'S' || (impl.linesChanged || 0) > 150
  if (wantsReview && impl.status === 'done') {
    const simp = await agent(simplifyPrompt(issue, impl), {
      label: `simplify ${tag}`, phase: 'Simplify', schema: IMPL_SCHEMA, model: 'sonnet', effort: 'medium',
    })
    if (simp?.summary) log(`${tag}: simplify: ${simp.summary.slice(0, 160)}`)
  }
  let check = null
  let review = null
  for (let round = 0; impl.status === 'done'; round++) {
    const suffix = round ? ` (round ${round + 1})` : ''
    ;[check, review] = await parallel([
      () => agent(checkPrompt(issue, impl), {
        label: `check ${tag}${suffix}`, phase: 'Check', schema: CHECK_SCHEMA, model: 'sonnet', effort: 'medium',
      }),
      () => wantsReview
        ? agent(reviewPrompt(issue, impl), {
            label: `review ${tag}${suffix}`, phase: 'Check', schema: REVIEW_SCHEMA, model: 'opus', effort: size === 'L' ? 'xhigh' : 'high',
          })
        : Promise.resolve({ findings: [] }),
    ])
    if (!check) { impl = { ...impl, status: 'stopped', condition: 'checker died' }; break }
    const gatePassed = /"pass":\s*true/.test(check.gateJson || '')
    const extraFailed = (check.extraChecks || []).some((c) => String(c.exitCode) !== '0')
    const blockers = (review?.findings || []).filter((f) => f.severity === 'blocker')
    const shouldFix = (review?.findings || []).filter((f) => f.severity === 'should-fix')
    const passing = gatePassed && !extraFailed && !(check.unmetCriteria || []).length && !blockers.length
    if (passing && !shouldFix.length) break
    if (passing && round === MAX_FIX_ROUNDS) break // remaining should-fix notes become a follow-up issue
    if (round === MAX_FIX_ROUNDS) {
      impl = { ...impl, status: 'stopped', condition: 'checks still failing after fix rounds', details: [check.gateFailures, ...(check.unmetCriteria || []), ...blockers.map((f) => f.problem)].filter(Boolean).join('; ').slice(0, 2000) }
      break
    }
    log(`${tag}: gate ${gatePassed ? 'pass' : 'FAIL'}, ${(check.unmetCriteria || []).length} unmet, ${blockers.length} blockers, ${shouldFix.length} should-fix; fix round ${round + 1}`)
    const fixed = await agent(fixPrompt(issue, impl, check, review), {
      label: `fix ${tag} (round ${round + 1})`, phase: 'Implement', schema: IMPL_SCHEMA, model, effort,
    })
    impl = fixed ? { ...impl, ...fixed, worktreePath: impl.worktreePath, branch: impl.branch } : { ...impl, status: 'stopped', condition: 'fixer died' }
  }

  const pub = await agent(publishPrompt(issue, impl, check, review), {
    label: `publish ${tag}`, phase: 'Publish', schema: PUBLISH_SCHEMA, model: 'haiku', effort: 'low',
  })
  const prUrl = pub?.result?.match(/https:\/\/github\.com\/\S+\/pull\/\d+/)?.[0]
  if (!prUrl) return { issue: issue.number, merged: false, deadline: impl.condition === 'deadline', result: pub?.result || `publish failed (${impl.status})` }
  const result = await land(issue, impl, prUrl, model, effort)
  return { issue: issue.number, merged: result.startsWith('merged'), result }
}

if (!repoRoot) throw new Error('args.repoRoot is required')
if (!issues.length) return { report: [] }

// An issue starts once every dependency in this run has merged. Stop starting new issues once the
// deadline is reached or too many issues fail in a row; issues already running finish.
const inRun = new Set(issues.map((i) => i.number))
const merged = new Set()
const failed = new Set()
const pending = [...issues]
const report = []
let failsInARow = 0
let halted = null
let wake = null
const signal = () => { if (wake) { const w = wake; wake = null; w() } }
const depsOf = (i) => (i.dependsOn || []).filter((d) => inRun.has(d))
const blockedBy = (i) => depsOf(i).filter((d) => failed.has(d))

function takeReady() {
  for (let k = 0; k < pending.length; k++) {
    const i = pending[k]
    if (blockedBy(i).length) {
      pending.splice(k--, 1); failed.add(i.number)
      report.push({ issue: i.number, merged: false, result: `skipped: dependency ${blockedBy(i).map((d) => `#${d}`).join(', ')} did not merge` })
      continue
    }
    if (depsOf(i).every((d) => merged.has(d))) return pending.splice(k, 1)[0]
  }
  return null
}

let inFlight = 0
await parallel(Array.from({ length: Math.min(LANES, issues.length) }, () => async () => {
  while (pending.length && !halted) {
    const issue = takeReady()
    if (!issue) {
      if (!pending.length) break
      if (!inFlight) {
        for (const i of pending.splice(0)) report.push({ issue: i.number, merged: false, result: `skipped: waiting on ${depsOf(i).filter((d) => !merged.has(d)).map((d) => `#${d}`).join(', ')}` })
        signal(); break
      }
      await new Promise((r) => { const prev = wake; wake = () => { prev?.(); r() } })
      continue
    }
    inFlight++
    const row = await runIssue(issue).catch((e) => ({ issue: issue.number, merged: false, result: `error: ${e.message}` }))
    inFlight--
    ;(row.merged ? merged : failed).add(issue.number)
    report.push(row)
    log(`#${row.issue}: ${row.result}`)
    if (row.deadline) halted = 'deadline reached'
    failsInARow = row.merged ? 0 : failsInARow + 1
    if (failsInARow >= MAX_FAILS_IN_A_ROW) halted = `${failsInARow} issues in a row did not merge`
    signal()
  }
  signal()
}))
if (halted) {
  log(`halted: ${halted}`)
  for (const i of pending.splice(0)) report.push({ issue: i.number, merged: false, result: `not started: ${halted}` })
}
return { report, halted }
