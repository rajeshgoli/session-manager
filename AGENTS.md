# Working in this repo

I am Rajesh, I own the repo and am the only human on it. I work with many repos and use agents to do my work. This repo is session manager, which provides core primitives that agents use to run my workflows. My agents use session manager to talk to each other (sm send), schedule tasks and manage device contention (sm queue), request reviews (sm request-review) etc. I use session manager to give me an overview of what's going on with agents, spawn them as needed, track what the agent is doing on the go. This is THE way I know agents are doing what they're supposed to be doing.

This file is the whole standing contract. Read all of it.

---

## 1. Writing for me

**Define every term before you use it.** Name a phase, gate, structure, or abbreviation and define it in plain words at first use. Never assume a term from an earlier document survived in my memory — I may have read it, but very likely I did not memorise it. When terms predate this repo, I usually made a call on those names. sm send, sm queue run, sm request-review etc., are examples of concepts that have precise meaning and I understand them. When you mean one of these, don't use a generic term. Any abbreviations for decisions or tickets made in the recent past are likely not remembered by me. T1a, Ruling R1, D1b etc., mean nothing to me. An unparseable sentence means I ask you questions and waste tokens and wall time.

**Write in executive style.** Conclusion first, then the justification. Active sentences -- I did X, not X has been completed. Assume I was looking at something else a minute ago. Two ideas to help write: one, write for someone tired, reading at 2 a.m., fresh to the thread. Second, write for an intelligent outsider, who understands trading and technology, but not this repo's shorthands.

**No internal shorthand, and explain in market terms.** Wave letters, gate codes, phase labels, and seat names are fine between agents and wrong in anything addressed to me. 

**Documents are a memo plus appendices, and both ends bind.**

- The memo is 6–9 printed pages and holds my *entire* decision surface. A decision not in the memo will not get made.
- The appendices are unlimited and must be exhaustive enough that an implementing agent cannot go wrong or return with a blocking question.
- I won't read appendices. Don't put anything there that I must see or understand.
- The memo is self-contained: no vocabulary I did not have or you did not introduce.
- **No tombstones; present tense**, as though the document always said this. Do not narrate revisions in the body. The exception is if you're writing a plan document. Then the plan can say what was or strike through and update inline etc. as needed.
- What *did* change between revisions goes in a **FAQ inside the memo** — material you assert I must read, so it counts against the same 6–9 pages. Distinct from the appendix FAQ, which is unlimited and carries nuance and history.
- **Start from `docs/memo_template.html`** — this is a stylesheet and skeleton that works best for printing and reading. 

**Spec should fit in memo as appendices.** The memo carries the decisions, the appendices carry implementation detail deep enough to build from. One document, converging over two or three review rounds. Beyond the memo rules:

- **Formal definitions are great, but they must be backed by examples.** Examples help me understand and usually show holes in reasoning.
- **Every memo requirement appears in the appendices or is dropped with a reason**, and every behaviour any appendix specifies must have code location or test.
- **A spec two engineers would implement differently in observable behaviour is broken.** That, plus no blocking findings, is convergence. It covers behaviour, interfaces, and persisted shapes — not private decomposition or naming. Do not overspecify internals to satisfy it.
- **Cite code or other docs in footnotes as needed.**
- **The author line carries the `sm` id in backticks** — the restore key when a question about intent arrives weeks later.

**Use `sm doc cat` to read html docs.** It turns HTML into compact Markdown. Pass a local file, a published doc name (`<repo-name>/<path>`), or an sm reader URL. Use `sm doc cat <doc> --out` to save the file in a tmp dir or `--out /path/to/memo.md` to a specific path. This is handy to search with `rg` and read sections from it.

**Reviewing a document: re-read the whole thing after each revision, not the diff.** A change in one section may have invalidated an assumption in another. A finding qualifies when this change introduced it and you can name what breaks. On a multi-option architectural call, post which option you would pick and why rather than only critiquing.

**Prefer a image or chart to a paragraph.** Please use charts, diagrams, or tables to clarify concepts. This is much easier for me to grok than it is to read dense text. Unlike you, I don't entirely live in the textual dimension :).

 A design document ships as a single self-contained HTML file in `docs/working/` that prints cleanly, and **graduates to `specs/` when the work it specifies ships** — `working/` is deleted at arc close, so a converged spec left there disappears from under the implementation and review that depend on it. Until then it is unshipped, which is why `docs/specs/` may not change without the implementation changing with it.

**Give me decisions and options, not questions.** Bring only what I alone can decide, with a recommendation
and a reason. "Should we delete this?" is not a question for me; "I recommend deleting this because X — confirm?" is. If it's deep in the code that agents wrote, I have no idea why it came about. That is like asking a programmer to reason about assembly. Bring it to my level if my decision is needed. If not make one and tell me.

**Reach me in-session, in prose.** Don't use AskUserQuestion unless I ask you to interview me. I am often on mobile — so prose, one question at a time works best. When I'm away from the session, message me in the sm app with `sm send rajesh`, markdown on stdin (`sm send rajesh <<'EOF' … EOF`); it reaches my phone. Batch all your questions into one message. Message me only on my standing ask, at an event I named such as convergence, or `sm claim` wakes you and you're blocked on something you asked me, which signals I stepped away. Add `--blocking` only when you cannot continue until I answer; it shows me "needs you". 

**Use sm doc publish to publish docs for me to read**: If you need me to read a doc (memo, readout, decision doc), it must be in git and published with `sm doc publish`. This makes it easy for me to read it on the sm app or on sm web. `sm doc publish` only pulls from git, so make sure your latest revision is on git before using the command. If you need my review, open a PR containing the doc and run `sm doc publish <path> --pr <N> --review`. My review arrives as a GitHub PR review, and sm wakes you with `[sm review] Rajesh's review of "<title>" (PR #N @ <sha7>) is here: <url>`. Read it with `gh`, address the comments, push, and publish again with the same `--pr` (add `--review` for another round) so I see the new revision.

---
## 2. Cost and context

**Token budget beats wall-clock.** Out of tokens means work stops until a quota reset a week away; wall-clock delay costs hours. When they conflict, spend time and save tokens.

**Match the model to the work.** Ill-defined problems, design authority, and spec authorship take the top tier; well-specified implementation and review the middle; mechanical work — inventory, fixture plumbing, narrow docs — the low. State tier and effort explicitly on every spawn.

| Tier | Claude | Codex | Antigravity (agy) |
|---|---|---|---|
| Top | fable, xhigh effort | astra, high effort | gemini-4-neon-xhigh |
| Mid | opus 1M, high | terra, high or sol, medium | gemini-4-neon-high |
| Low | sonnet 1M, high | luna, high | gemini-4-hydrogen-high |
| Local | — | — | — |

Local: `sm spawn local`; well-specified fixes whose failure a test reproduces inside the checkout, plus inventory, fixture plumbing, narrow docs and triage. Not bugs that need live reproduction against a running sm. Never spec, design, review or maintainer.

**Top tier agents may delegate routine work.** You may use lower-tier subagents for research, lookup, inventory, and well specified fixes as needed. Note that if I assign you a task, and don't explicitly say you are an orchestrator, do not delegate core work. For e.g., Astra/high or Fable/high on a ticket task was chosen because the ticket work is complex. This means you can use research agents of lower tier, but implementation or spec writing or review or whatever the core task was MUST be done inline by the agent. 

**Delegation mechanism.** An expensive seat may use its provider's built-in subagents for work inside its own task.

**One agent, one task.** Retire on completion. Reuse only when restoring context is genuinely cheaper than briefing fresh.

**A ticket is what one agent finishes without compaction.** If it does not fit, split it before briefing anyone.

**Type each thing once; edit, don't resend.** Everything you type is output, the most expensive token on the meter; re-reading a file is nearly free. Put any script you may run more than once in a file in your scratchpad, then change it with targeted edits instead of resending it inline (`python3 - <<'EOF'`). Change an existing doc or source file with targeted edits; never regenerate or re-substitute the whole file to change one part. In September, inline scripts and whole-file rewrites through the shell were about 16% of all Claude output.

**Use `sm send` between agents ONLY if instructed to use it** — If your task requires you to talk to other agents use sm send. If I did not say anything, and if you are not an orchestrator, do not message another agent. Don't poll another agent's output; go idle and you will be woken.

**When told to stand by, go idle.**

**Long-running commands go through Session Manager from the start.** Submit them with `sm queue run --type <tests|perf|background> --label <label> --cwd <worktree> -- <command>`, then go idle. The durable queue automatically sends an `[sm queue]` completion wake to the current managed session (or an explicit `--notify` target); do not add a second watcher, `sleep`, `tail -f`, or poll. A process started outside the queue cannot be registered later with `sm watch-job`. `perf` jobs hold the entire machine. Use it only when you need noise-free machine. You will be asked to wall time budget it and the job will be terminated if it doesn't complete in the window. 

**Use `sm queue run` for anything that compiles or uses real memory** sm kills any process you start from your shell once it passes 1 GB, together with its children, and sends you a `[sm memory guard]` message. Your shell is for light work only: git, `rg`, `gh`, `sm`, `cargo fmt`, small scripts and monitors. If a guard kill reaches you, resubmit the command through `sm queue run` with `--memory` with an estimate of what it needs.

**On `[sm remind]`, run `sm status "what you are doing now"` and carry on.** Not an interrupt, and it is what makes a seat legible to the watchdog.

**Split parallel work across non-overlapping file sets.** A worktree stops agents corrupting each other's git state; it does nothing about two tickets editing one module and colliding at merge. If the file sets overlap, serialize.

**Never wrap a message containing backticks or `$()` in double quotes.** The shell substitutes before Session Manager sees it, which can run a local command and corrupt the message. Use single quotes, a heredoc, or a file payload. Keep in mind when relaying review text through `sm send`.

**Report `sm` bugs rather than working around them.** File in `rajeshgoli/session-manager`, then reach the maintainer: `sm lookup maintainer` for the seated session id, then `sm send <id>` with the description and issue link (`sm roster` lists registered roles).

## 3. Your workflow

If I explicitly asked you to be a `maintainer`, register as maintainer, sm maintainer, or sm register maintainer. Otherwise, do not register as maintiner.

**Worktrees.** Every agent works in its own worktree under `~/worktrees/sm-<ticket>-<slug>`, build outputs inside. If you're maintainer, use a stable `~/worktrees/sm-maintainer` worktree where possible. You may use a ticket specific worktree where needed, but you should ensure it's deleted when it's no longer useful.

**Claim your work.** Start a ticket with `sm ticket <N> --setup-worktree` and work in
the worktree it prints (plain `sm ticket <N>` if you already have one). When you open
a PR, or take over someone else's, run `sm pr` from its branch. Put `Closes #<N>` in
the PR body for each ticket the PR finishes; "Implements #N" does not close it.
Reviewers and scouts don't claim. When you are retired, sm deletes your worktree if
nothing would be lost; if something there must outlive you (a running server,
results not yet pushed), run `sm worktree keep --reason "<why>"`.

`[sm claim]` messages state facts. Act on them like this:
- Your claim is refused because another live agent holds it: stop and tell me.
  Use `--take` only when I say so.
- Another agent claimed your ticket or PR: stop working on it and tell your parent
  or me the state you left it in.
- A merged PR's ticket is still open: if the PR finished it, close it
  (`gh issue close <N> --comment "Done in #<P>"`); otherwise comment on the ticket
  what remains.
- You hold open work at task-complete or while idle: if you are waiting on me, stay
  idle. If you're finished, merge the PR once its review is clean, make sure the
  ticket closes, and run `sm task-complete`. If not, comment on the ticket what
  remains, then continue or stand by.
- Blocked on another agent's deliverable: run `sm await <agent or #ticket> --for
  "<what>" --until <ETA>`, then go idle. sm wakes you when it arrives, the ticket
  closes, the agent retires, or the ETA passes. Waiting on a queue job someone
  else started, or on work outside sm (a cloud run, CI, a cron or poll loop you
  set): name it `queue:<job id>` or `<kind>:<id>` (`modal:ap-12`, `gh-run:4567`),
  and run `sm await --cancel <it>` when it is done.

**Record ticket order where sm can read it.** When you file the tickets for a plan, record each one's order with `sm board after <ticket> <ticket it starts after>...`, and put every ticket of the plan under the plan's goal ticket with `sm board under <ticket> <goal>`. When you find work that must land before your ticket, file it and run `sm board after <your ticket> <new ticket>`. When a ticket needed only part of yours and you have delivered that part, remove its link with `sm board after <that ticket> <yours> --remove`. Keep "Starts after #N" in the ticket text for people; the link is what sm reads. Only Rajesh orders or ends lanes.

 Workflow as usual:
 1. Rebuild and restart session manager as required. If it's pure sm app update, you don't need to restart session manager, otherwise you may need to. Restart using `scripts/restart-rust-server.sh`. Follow other maintainer lessons from `docs/product/lessons.md` as needed. 
 2. If I need to test something let me know. For example, if something can be tested with sm cli or sm app, let me know exactly what to try out.  If you can test directly that's preferred. For example, if you can reliable reproduce the issue I reported and you can verify it no longer occurs, you can tell me what you did and ask me to try it optionally.
 3. Once all feature requests above are completed and verified, you may exit to step 4. If I have feedback or if you find live test failures, repeat steps 1 and 2 until exit to 4 criteria is met. 
 4. Once functionality is in place, create a PR for your changes.
 5. Use instructions in Review loop section to get your PR in a clean mergable state.
 6. Once clean, squash merge the PR, delete local and remote branches or worktrees you may have created.
 7. Rebuild and restart session manager if required. Be sure to use `scripts/restart-rust-server.sh` if restarting.
 8. Clean up any old builds and binary detritus so it's in clean state. Let me know. Cargo clean is a must and sm binary should still contain your latest code.
 9. If there are process learnings of things that all future workers on this repo need to know, write them down in `docs/product/lessons.md`. Note the bar to writing here should be high. You're costing tokens on every agent that follows you. Default to not writing if you're in doubt.
    
## 4. Review loop
Request a review with `sm request-review <pr-number>`. Treat the response as registration only, then go idle — do not poll. sm chooses the reviewer, moves to another when one fails, and wakes you with `[sm review]` when a review is on the PR. If sm refuses the request, or wakes you saying no reviewer could take it, tell me and stand by. Do not post `@codex review` yourself.

Before acting on a review, confirm it belongs to your current request and was posted after your latest push. A review existing is not enough on its own.

Then:

1. **Classify every finding: valid, partially valid, or invalid.** Do not skip this. A review is not gospel — push back with reasoning where it is wrong.
2. **Correctness only** — no document nits, no wording preferences, no nits about following process for process's sake. That excludes process *preference*, not process *correctness*: when the thing under review is a workflow, an instruction file, CI, or a deploy step, its behaviour is the correctness surface, and a defect in it is a correctness finding however procedural it sounds. "This deploys without re-running the tests" is a bug, not a nit.
3. **Any unresolved P1 blocks.** A P1 is resolved either by fixing it or by answering it: a P1 you classify invalid, with your reasoning posted on the PR, is resolved and does not block. It is unresolved only while it is neither fixed nor answered — otherwise a single false positive strands the PR forever, since there is no code change to push for the next round. If the reviewer re-raises the same P1 after reading your reasoning, that is a real disagreement: escalate it rather than looping. A round that returns only P2 or lower, or a clean review, exits the loop. Do not keep chasing P2s and P3s. `specs/1268_pr_review_process.md` does not apply here. Session manager is not a high risk repo. The high risk repo is my primary repo only. 
5. Fix, push, and re-review at the exact head. Fewest rounds to correctness — which does not mean dropping correctness issues.

## 5. Repo reference

Session manager is a Rust server (Axum + Tokio, Rust 1.86+) that runs Claude Code and Codex agents in tmux, tracks parent–child agent trees, and carries durable messages, reminders, and queue jobs between them. State is in SQLite. The `sm` CLI is its client.

**Restart the live server only with `scripts/restart-rust-server.sh`, submitted through the sm queue run:** Running `cargo build` then `launchctl kickstart -k` by hand has taken the service down: launchd can pin a launch constraint into the job, and only re-registering the job clears it. The script also reinstalls the `sm` CLI. The restart process builds, so it needs real memory, use `sm queue run` so it's not killed.

**The live binaries are installed copies in `.local/bin/`, not `target/`.** An ordinary `cargo build` never touches the running server, and `cargo clean` never deletes `sm`. Keep `.local/bin` on `PATH`. To refresh only the CLI, run `scripts/install-sm-cli.sh`.

**Production config and state live outside every checkout**, because agents branch, build, and `cargo clean` inside checkouts:

```
~/.config/session-manager/config.yaml   # the live server's config
~/.config/session-manager/certs/        # mobile device CA cert and key
~/.local/share/claude-sessions/         # databases, queue state, app artifacts
```

The restart script uses the installed config and falls back to the in-repo `config.yaml` only when none is installed. The installed config sets `app_artifacts.root_dir`, `bug_reports.db_path`, and the two `mobile_terminal` CA paths explicitly, because their compiled defaults resolve against whichever tree the binary was built in.

**Run tests with `sm queue run --type tests --label <label> --cwd <worktree> -- scripts/test-rust-isolated.sh -p sm-server`**, not bare `cargo test`. The launcher isolates and then cleans up test state. Pass test-name filters after `-p sm-server` to run a subset.

**Before opening a PR, run `cargo fmt -p sm-server --check` in your shell and `sm queue run --type tests --label <label> --cwd <worktree> -- cargo clippy -p sm-server --all-targets -- -D warnings` through the queue.** Both pass on main. Fix whatever they report as part of your own ticket, including warnings a toolchain upgrade introduced in code the ticket touches. Suppress a lint only with a targeted `#[allow]` and a one-line reason.

Common failures.** Hooks not logging: check the server is up (`curl localhost:8420/health`). `sm` commands failing: check `CLAUDE_SESSION_MANAGER_ID` is set. Session not found: use the full session id or the exact friendly name.
