export const meta = {
  name: 'implement-epic',
  description: 'Implement → check (gate script + review) → fix → PR (the lander merges on green CI), for rust-mail issues in dependency order, until a deadline',
  whenToUse: 'Run via /implement; args = { issues: [{number,title,size,area?,model?,effort?,dependsOn?,pr?,branch?}], repoRoot, deadline }',
  phases: [
    { title: 'Implement', detail: 'one worktree per issue, 2 at a time; model/effort follow Size' },
    { title: 'Simplify', detail: 'every change: the simplify skill plus comment-sicko and Rust rules, before checks and review' },
    { title: 'Check', detail: 'scripts/gate.sh decides; a fresh reviewer reads every diff; blockers and should-fix both fixed; 2 fix rounds' },
    { title: 'Publish', detail: 'PR on pass, STOP comment + blocked label otherwise', model: 'haiku' },
    { title: 'CI fix', detail: 'PRs the lander labelled ci-failed come back as fix items; CI itself is waited on by scripts/harness/lander.sh, never by an agent' },
  ],
}

const REPO = '2002Bishwajeet/rust-mail'
const MAX_FIX_ROUNDS = 5 // hard cap; the loop stops earlier once fixing stops making progress
const MAX_SHOULD_FIX_ROUNDS = 2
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

const slug = (t) => t.toLowerCase().replace(/[^a-z0-9]+/g, '-').replace(/^-|-$/g, '').slice(0, 40).replace(/-$/, '')
const cdInto = (impl) => `\`cd ${impl.worktreePath}\` first (if it no longer exists: \`git -C ${repoRoot} worktree add ${impl.worktreePath} ${impl.branch}\`, then cd)`
const CLOCK = `The run has a deadline: \`${repoRoot}/scripts/harness/clock.sh ${deadline || ''}\` prints the time left. Check it when you start and before any long step, and size your work to fit.`
const HEAVY = `Run cargo builds, tests and clippy only through \`scripts/harness/serial.sh <cmd> > /tmp/rm-<issue>-<step>.log 2>&1; echo exit=$?\` (machine-wide lock; the box has 16 GB), in the foreground with a 600000 ms timeout. If it timed out while the log shows only \`[heavy] waiting for lock\`, run it again (up to 3 times): waiting for the lock is never a failure. Read \`tail -40\` of the log, plus \`grep -nE '^error|warning: unused|FAIL|panicked' <log> | head -40\` when it failed.`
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
    // Function first until the owner's UI design session (docs/DESIGN.md): no taste/motion skills for now.
    s.push(repo('gpui-kit'), `${repo('gpui-kit-design-guides')} and docs/DESIGN.md (DESIGN.md wins where they differ)`, '~/.claude/skills/accessibility/SKILL.md')
  }
  return `Before writing code, read these skills and follow them where they don't contradict CLAUDE.md, docs/DESIGN.md or the spec: ${s.map((p) => `\`${p}\``).join(', ')}.`
}

function implementPrompt(issue) {
  const branch = `agent/${issue.number}-${slug(issue.title)}`
  return `Implement GitHub issue #${issue.number} of ${REPO}: "${issue.title}".

You are in a fresh git worktree. Run \`pwd\` and \`git fetch origin\`. If \`git ls-remote --exit-code --heads origin ${branch}\` finds the branch, an earlier agent ran out of fix rounds on it: continue that work instead of starting over. Free the branch if an old worktree holds it (\`git -C ${repoRoot} worktree list --porcelain\`; \`git -C ${repoRoot} worktree remove -f -f <path>\`; \`git -C ${repoRoot} branch -D ${branch}\`), then \`git checkout -b ${branch} origin/${branch} && git merge origin/main\`, and start from the problems in the issue's newest "needs-fix" comment. Otherwise \`git checkout -b ${branch} origin/main\`. ${CLOCK} If less than 20 minutes are left, return status "stopped" with condition "deadline" without starting.

Read the issue (\`gh issue view ${issue.number} -R ${REPO} --comments\`) and the docs/SPEC.md sections and ADRs it names. The issue's Goal and Acceptance criteria are the completion criteria. The only reasons to stop early are its STOP conditions and those in docs/HARNESS.md (Unattended runs); docs/LICENSING.md says which licences to accept yourself. Copy first: find this issue's rows in docs/PRIOR-ART.md and start from those files (clones in ~/agent-work/prior-art/), ported to our latest versions.

${skillsFor(issue)}

Write tests first for logic, then the code. ${HEAVY} ${GATE} ${UI_AREAS.test((issue.area || '').toLowerCase()) ? UI : ''}

Work only inside this worktree, never in ${repoRoot} itself. Commit on the branch with conventional commits referencing #${issue.number}. ${NO_ATTRIBUTION} Don't push or open a PR; a later stage does. Before returning, run \`scripts/harness/serial.sh scripts/gate.sh --changed\` and make sure it passes, or say exactly what still fails.`
}

function simplifyPrompt(issue, impl) {
  return `Simplify the change for issue #${issue.number} of ${REPO}, branch ${impl.branch}. ${cdInto(impl)} and work only there.

1. Run the simplify skill (Skill tool, skill "simplify") on this branch's diff against origin/main (\`git diff origin/main...HEAD\`) and let it apply its fixes. If the Skill tool isn't available, do its job by hand: reuse, simplification, efficiency and altitude cleanups in the lines this branch added.
2. Then apply the project rules it may not know: \`.claude/agents/comment-sicko.md\` (delete narrating comments; rename or extract instead) and \`${repoRoot}/.claude/skills/rust-best-practices/SKILL.md\` (needless clones and allocations, \`Box<dyn>\` where a concrete type works, single-use traits or wrappers, dead code). \`rg\` for existing helpers before keeping a near-copy.
Keep behaviour, tests, and anything the spec or ADRs require.
If anything changed: ${HEAVY} run \`scripts/harness/serial.sh scripts/gate.sh --changed\`; if it fails and you can't fix it quickly, \`git checkout -- .\` to drop the edits. Commit passing edits as \`refactor: simplify #${issue.number}\`. ${NO_ATTRIBUTION} Don't push.
Return the implementer fields (status "done") with summary = what was removed or changed, or "nothing to simplify".`
}

function checkPrompt(issue, impl) {
  return `Check issue #${issue.number} of ${REPO}, branch ${impl.branch}. ${cdInto(impl)} and work only there. Don't edit, commit or push.

1. Run \`scripts/harness/serial.sh scripts/gate.sh --changed > /tmp/rm-${issue.number}-gate.log 2>&1; echo exit=$?\` (600000 ms timeout, foreground). Copy \`.harness/gate.json\` verbatim into gateJson, and every FAIL block from the log verbatim into gateFailures.
2. Run the issue's \`## Verification\` commands other than \`scripts/gate.sh\` and \`scripts/ui-check.sh\` (CI's ui job runs that one and the lander won't merge without it), in order (\`gh issue view ${issue.number} -R ${REPO}\`). ${HEAVY}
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
3. ${impl.condition === 'needs-fix'
    ? `This is not a STOP: the fix rounds ran out of progress. Title the comment "needs-fix" and list the open problems so the next agent starts from them. \`gh label create needs-fix --color FBCA04 --description "Fix rounds ran out; the next wave continues the branch" -R ${REPO} 2>/dev/null || true\`, then \`gh issue edit ${issue.number} -R ${REPO} --add-label needs-fix\`. Don't add blocked, unless the issue already has two earlier "needs-fix" comments: then add blocked too, since three fresh agents couldn't finish it.`
    : 'Unless the condition is "deadline": `gh issue edit ' + issue.number + ' -R ' + REPO + ' --add-label blocked`.'}
4. ${cdInto(impl)}; if \`git log origin/main..HEAD --oneline\` is non-empty, \`git push -u origin ${impl.branch}\`. Never push to main.
${NO_ATTRIBUTION} No PR. Return result "stopped: <condition>".`
  }
  const shouldFix = (review?.findings || []).filter((f) => f.severity === 'should-fix')
  return `Open the PR for issue #${issue.number} of ${REPO}. ${cdInto(impl)}.
1. \`gh label create agent-harness --color 5319E7 --description "PR opened by the agent harness" -R ${REPO} 2>/dev/null || true\`
2. \`git push -u origin ${impl.branch}\` (never to main).
3. Write the PR body to a file: first line \`Closes #${issue.number}\`; \`## Summary\` for a human reviewer (what changed and why, from the notes below); \`## Checks\` with the gate result as a table \`check | exit\` from the gate JSON and the other checks as \`command | exit\`; remaining should-fix notes as a list; owner-only items as unchecked \`- [ ]\` boxes. ${NO_ATTRIBUTION}
4. \`gh issue edit ${issue.number} -R ${REPO} --remove-label needs-fix 2>/dev/null || true\`, then \`gh pr create -R ${REPO} --base main --head ${impl.branch} --label agent-harness --title ${JSON.stringify(`${issue.title} (#${issue.number})`)} --body-file <file>\`
5. Only if there are should-fix notes: open one follow-up issue \`gh issue create -R ${REPO} --title ${JSON.stringify(`Follow-up to #${issue.number}: review notes`)} --body-file <file>\` with \`## Goal\`, \`## Scope\`, \`## Acceptance criteria\` (one box per note), \`## Verification\` (\`scripts/gate.sh\`), \`## STOP conditions\` (none beyond CLAUDE.md) and \`## Metadata\` (Size: S, Depends on: #${issue.number}, Area: ${issue.area || 'engine'}). ${/^Follow-up to /.test(issue.title)
    ? 'This issue is itself a follow-up, so do not schedule the new one: no agent-ready label (the owner decides), which keeps a run from feeding itself.'
    : `Schedule it: add the \`agent-ready\` label, and attach it to the epic so the next wave picks it up: \`p=$(gh api repos/${REPO}/issues/${issue.number}/parent --jq .number 2>/dev/null || echo ${epic || ''})\`; if p is set, \`gh api -X POST repos/${REPO}/issues/$p/sub_issues -F sub_issue_id=$(gh api repos/${REPO}/issues/<new number> --jq .id)\`.`}
6. Owner-only items don't block merging: if there are any, copy them as \`- [ ]\` lines into a comment on the owner checklist issue (\`cat ${repoRoot}/.harness/owner-issue\`), headed "From <PR URL>".
Don't merge or wait for CI: scripts/harness/lander.sh merges it when CI is green. Return the PR URL.

Notes: ${JSON.stringify(impl.summary)}
Gate: ${JSON.stringify(check?.gateJson || '')}
Other checks: ${JSON.stringify(check?.extraChecks || [])}
Should-fix: ${JSON.stringify(shouldFix.map((f) => `${f.file}: ${f.problem}`))}
Owner-only: ${JSON.stringify(check?.ownerOnly || [])}`
}

function ciFixPrompt(issue) {
  return `CI failed on PR ${issue.pr} (issue #${issue.number} of ${REPO}, branch ${issue.branch}). ${CLOCK}
1. Find the worktree that has the branch: \`git -C ${repoRoot} worktree list --porcelain\` (the \`worktree\` line above \`branch refs/heads/${issue.branch}\`). If none, \`git -C ${repoRoot} fetch origin && git -C ${repoRoot} worktree add ${repoRoot}/.claude/worktrees/fix-${issue.number} ${issue.branch}\`. cd there, \`git fetch origin && git pull --ff-only\`.
2. The failure is in the newest PR comment that starts with \`<!-- lander:ci-failed -->\` (\`gh pr view ${issue.pr} --comments\`). For more, \`gh pr checks ${issue.pr}\` and \`gh run view <id> --log-failed | tail -120\`.
3. Fix it within the issue's scope. For a merge conflict, \`git merge origin/main\` and keep both sides' intent. ${HEAVY} Run \`scripts/harness/serial.sh scripts/gate.sh --changed\` until it passes (for UI changes also \`scripts/ui-check.sh\` and read the screenshots).
4. Commit (\`fix: CI for #${issue.number}\`), \`git push\`, then \`gh pr edit ${issue.pr} -R ${REPO} --remove-label ci-failed\` so the lander picks it up again. Don't wait for CI. ${NO_ATTRIBUTION}
Return status done, or stopped with the condition if a real STOP applies.`
}

async function runIssue(issue) {
  const tag = `#${issue.number}`
  const size = issue.size || 'M'
  const effort = issue.effort || EFFORT[size] || 'high'
  const model = issue.model || (size === 'S' ? 'sonnet' : 'opus')
  if (issue.pr) {
    const fixed = await agent(ciFixPrompt(issue), { label: `ci-fix ${tag}`, phase: 'CI fix', schema: IMPL_SCHEMA, model, effort })
    if (!fixed || fixed.status === 'stopped') return { issue: issue.number, merged: false, deadline: fixed?.condition === 'deadline', result: `CI fix stopped (${fixed?.condition || 'fixer died'}): ${issue.pr}` }
    return { issue: issue.number, published: true, result: `CI fix pushed: ${issue.pr}` }
  }
  let impl = await agent(implementPrompt(issue), {
    label: `implement ${tag}`, phase: 'Implement', schema: IMPL_SCHEMA, isolation: 'worktree', model, effort,
  })
  if (!impl) return { issue: issue.number, result: 'stopped: implementer died' }
  if (impl.status === 'stopped' && impl.condition === 'deadline') return { issue: issue.number, deadline: true, result: 'not started: deadline' }

  // Every change gets the simplify pass and then a fresh reviewer.
  if (impl.status === 'done') {
    const simp = await agent(simplifyPrompt(issue, impl), {
      label: `simplify ${tag}`, phase: 'Simplify', schema: IMPL_SCHEMA, model: 'sonnet', effort: 'medium',
    })
    if (simp?.summary) log(`${tag}: simplify: ${simp.summary.slice(0, 160)}`)
  }
  let check = null
  let review = null
  let lastOpen = Infinity
  let stalls = 0
  for (let round = 0; impl.status === 'done'; round++) {
    const suffix = round ? ` (round ${round + 1})` : ''
    ;[check, review] = await parallel([
      () => agent(checkPrompt(issue, impl), {
        label: `check ${tag}${suffix}`, phase: 'Check', schema: CHECK_SCHEMA, model: 'sonnet', effort: 'medium',
      }),
      () => agent(reviewPrompt(issue, impl), {
        label: `review ${tag}${suffix}`, phase: 'Check', schema: REVIEW_SCHEMA, model: size === 'S' ? 'sonnet' : 'opus', effort: size === 'L' ? 'xhigh' : 'high',
      }),
    ])
    if (!check) { impl = { ...impl, status: 'stopped', condition: 'checker died' }; break }
    const gatePassed = /"pass":\s*true/.test(check.gateJson || '')
    const extraFailed = (check.extraChecks || []).some((c) => String(c.exitCode) !== '0')
    const blockers = (review?.findings || []).filter((f) => f.severity === 'blocker')
    const shouldFix = (review?.findings || []).filter((f) => f.severity === 'should-fix')
    const passing = gatePassed && !extraFailed && !(check.unmetCriteria || []).length && !blockers.length
    if (passing && !shouldFix.length) break
    if (passing && round >= MAX_SHOULD_FIX_ROUNDS) break // remaining should-fix notes become a follow-up issue
    // Keep fixing while each round leaves fewer open problems; two rounds without progress, or the cap, hands
    // the branch to a fresh agent in the next wave (needs-fix) instead of blocking on the owner.
    const open = (gatePassed ? 0 : 1) + (extraFailed ? 1 : 0) + (check.unmetCriteria || []).length + blockers.length
    stalls = passing || open < lastOpen ? 0 : stalls + 1
    lastOpen = open
    if (!passing && (stalls >= 2 || round === MAX_FIX_ROUNDS)) {
      impl = { ...impl, status: 'stopped', condition: 'needs-fix', details: [check.gateFailures, ...(check.unmetCriteria || []), ...blockers.map((f) => `${f.file}: ${f.problem}`)].filter(Boolean).join('; ').slice(0, 3000) }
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
  return { issue: issue.number, published: true, result: `published: ${prUrl} (the lander merges it when CI is green)` }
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
// A lane with nothing left in this wave asks select.mjs for issues that became ready since the wave
// started (a dependency merged through the lander), instead of idling until the slowest lane finishes.
const REFILL_SCHEMA = {
  type: 'object',
  properties: {
    ready: { type: 'array', items: { type: 'object' }, description: 'the "ready" rows of select.mjs --json, verbatim' },
    ciFailed: { type: 'array', items: { type: 'object', properties: { number: { type: 'number' }, pr: { type: 'string' }, branch: { type: 'string' } }, required: ['number', 'pr', 'branch'] }, description: 'open agent-harness PRs labelled ci-failed' },
  },
  required: ['ready', 'ciFailed'],
}
// A PR the lander flagged mid-wave comes back as a CI-fix row, at most twice per wave (the lander blocks it after its own cap).
function ciRows(list) {
  const rows = []
  for (const i of list || []) {
    if (!i?.pr || busyPrs.has(i.pr) || (ciTries.get(i.pr) || 0) >= 2) continue
    ciTries.set(i.pr, (ciTries.get(i.pr) || 0) + 1); busyPrs.add(i.pr); rows.push({ ...i, dependsOn: [] })
  }
  return rows
}
// refill() only runs once `pending` is empty, which in a long wave can be hours. So after each issue a lane
// also asks for ci-failed PRs and puts their fix rows at the front of the queue.
const CI_SCHEMA = { type: 'object', properties: { ciFailed: REFILL_SCHEMA.properties.ciFailed }, required: ['ciFailed'] }
let ciChecking = null
function ciCheck() {
  if (!ciChecking) {
    ciChecking = agent(`Run \`gh pr list -R ${REPO} --state open --label agent-harness --label ci-failed --json number,url,headRefName\` and return each as { number: <the issue number in the branch name agent/<n>-…>, pr: <url>, branch: <headRefName> } in "ciFailed". Do nothing else.`, {
      label: 'ci-failed check', phase: 'Implement', schema: CI_SCHEMA, model: 'haiku', effort: 'low',
    }).then((r) => {
      const rows = ciRows(r?.ciFailed)
      pending.unshift(...rows)
      if (rows.length) log(`ci-failed first: ${rows.map((i) => `#${i.number}`).join(', ')}`)
    }, () => {}).finally(() => { ciChecking = null })
  }
  return ciChecking
}
let refilling = null
const busyPrs = new Set()
const ciTries = new Map()
// A lane waiting on a long dependency wakes when the lander merges or flags a PR (or after 9 minutes), so a
// ci-failed PR is fixed mid-wave instead of after the slowest lane. wait-prs.sh does the waiting, not the agent.
let watching = null
function watchPrs() {
  if (!watching) {
    watching = agent(`In ${repoRoot}, run \`scripts/harness/wait-prs.sh 9\` in the foreground (600000 ms timeout) and return its last line. Do nothing else.`, {
      label: 'watch PRs', phase: 'Implement', model: 'haiku', effort: 'low',
    }).finally(() => { watching = null })
  }
  return watching
}
async function refill() {
  if (!refilling) {
    refilling = agent(`In ${repoRoot}, run \`node scripts/harness/select.mjs ${epic || issues.map((i) => i.number).join(' ')} --json\` (600000 ms timeout) and return its "ready" array verbatim. Also run \`gh pr list -R ${REPO} --state open --label agent-harness --label ci-failed --json number,url,headRefName\` and return each as { number: <the issue number in the branch name agent/<n>-…>, pr: <url>, branch: <headRefName> } in "ciFailed". Do nothing else.`, {
      label: 'refill', phase: 'Implement', schema: REFILL_SCHEMA, model: 'haiku', effort: 'low',
    }).then((r) => {
      const fresh = (r?.ready || []).filter((i) => i?.number && !inRun.has(i.number))
      for (const i of fresh) inRun.add(i.number)
      fresh.push(...ciRows(r?.ciFailed))
      pending.push(...fresh)
      if (fresh.length) log(`refill: ${fresh.map((i) => `#${i.number}`).join(', ')}`)
      return fresh.length
    }).finally(() => { refilling = null })
  }
  return refilling
}
await parallel(Array.from({ length: LANES }, () => async () => {
  for (;;) {
    if (halted) break
    if (!pending.length && (!inFlight || !(await refill()))) break
    const issue = takeReady()
    if (!issue) {
      if (!pending.length) continue
      if (!inFlight) {
        for (const i of pending.splice(0)) report.push({ issue: i.number, merged: false, result: `skipped: waiting on ${depsOf(i).filter((d) => !merged.has(d)).map((d) => `#${d}`).join(', ')}` })
        signal(); break
      }
      if (await refill()) continue
      await Promise.race([new Promise((r) => { const prev = wake; wake = () => { prev?.(); r() } }), watchPrs()])
      continue
    }
    inFlight++
    const row = await runIssue(issue).catch((e) => ({ issue: issue.number, merged: false, result: `error: ${e.message}` }))
    inFlight--
    if (issue.pr) busyPrs.delete(issue.pr)
    if (row.merged) merged.add(issue.number)
    else if (!row.published) failed.add(issue.number)
    report.push(row)
    log(`#${row.issue}: ${row.result}`)
    if (row.deadline) halted = 'deadline reached'
    if (!halted && pending.length) await ciCheck()
    failsInARow = row.merged || row.published || /needs-fix/.test(row.result) ? 0 : failsInARow + 1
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
