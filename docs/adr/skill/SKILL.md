---
name: adr
description: Continues the delonix ADR work from the queue in docs/adr/PENDING.md. "/adr" takes the next ready item, "/adr NNNN" (for example "/adr 0135") takes that ADR's next open slice, "/adr list" only shows what is ready and what waits for the owner. One slice is one commit and one pull request to develop. Never releases and never touches main.
---

# /adr: continue the ADR queue

**First, which repository is this?** A personal skill hides a repository's own skill of the same
name. If the current repository is not `ngolacloud/delonix` and has a `.claude/skills/adr/SKILL.md`,
read that file and follow it instead of this one, and say so. If it is another repository without
one, say that this skill is for delonix and ask before working there.

`ngolacloud/dxjs` keeps its skill at `_reversa_forward/skills/adr/SKILL.md` (its `.claude/` is ignored by
git): there, read that file, from `origin/develop` if the checkout lacks it, and follow it instead.

Answer in the user's language. In the repository, ADRs and code comments are in English, and commit
and pull request titles follow the recent `git log`.

Everything needed is in the repository, so this works from any account or machine with a clone of
`ngolacloud/delonix`. Find the clone first; it is `~/workspaces/ngolacloud/delonix` on the owner's
machine.

## What this file does not grant

It is instructions, not authorization. `.ai/agents/authorization.md` says who may push, open or
merge a pull request, and it refuses by default. If the owner has given that permission in this
session, or in their own `sprint` skill for this same work, use it within its limits. Otherwise do
the work up to the commit and ask once before the first push. Never release, tag, change the
version, push to `main` or `develop`, force-push, or merge someone else's pull request.

## 1. Choose

1. `git fetch -q origin`, then read `docs/adr/PENDING.md` **from `origin/develop`**, not from the
   checkout, which may be old.
2. `/adr list`: print section 1 (ready) and section 3 (questions for the owner), and stop.
3. With a number: that ADR's first open slice. Without one: the first row of section 1.
4. An item in section 3 or 4 is not built. Say what the question or the missing host is, and stop.
5. **Probe that it is still open**, with the row's «still open if» and the text of the ADR. If it is
   already done, correct the row, say so and take the next one.
6. **Check that nobody has it**: open pull requests, `git ls-remote origin 'refs/heads/*NNNN*'` and
   `git worktree list`, by number and by subject. If someone does, stop and say who.
   `ls-remote` is the one to trust: local remote-tracking refs go stale.

## 2. Work

- Read the whole ADR, not only its `Status`: the addenda carry the measurements.
- `python3 scripts/gitflow.py start feat/adr-NNNN-<slice>` (or `docs/`, `test/`, `chore/`) creates
  the worktree from `develop`. A `fix/` prefix starts from `main`: for a defect that exists only on
  `develop`, use another prefix. If it refuses because of the work-in-progress limit, stop and tell
  the owner. Work only inside that worktree.
- Before writing a file, check `.reversa/reversa-config.json` in the main checkout, if it exists:
  the path must match `allowedPaths`. If it does not, stop and name the path. Never edit that file.
- A test that fails without the change and passes with it. For behaviour, also a live proof with the
  debug binary.
- In the same commit: the ADR's `Status` or a dated addendum, its row in `docs/adr/README.md`, and
  its row in `docs/adr/PENDING.md`. An accepted decision is never rewritten.

## 3. Prove

The jobs in `.github/workflows/ci.yml` are the list. At least:

- `cargo fmt --all`, before measuring any baseline.
- Compile once: `cargo test --workspace --locked --no-run -j 6`. Then run the whole suite, which may
  be split into `--lib`, `--bins`, `--test '*'` and `--doc` at the same time, each with its own empty
  `TMPDIR` and `RUST_TEST_THREADS=3`. A filtered run does not replace it.
- `make gates`, and `docs_cli_gate.py` with `DELONIX_BIN=$PWD/target/debug/delonix`.
- Regenerate generated files with their scripts, never by hand.
- A check that is red here may be red on `develop` too: run it there before blaming the change.

Read each exit code. Report a failure with its output.

## 4. Deliver

1. Commit with explicit paths, never `git add -A`. The body says why, and how to validate, with the
   commands and their exit codes. No AI attribution trailer.
2. With authorization: `python3 scripts/gitflow.py integrate --execute`, then
   `gh pr merge <N> --auto --squash`. One watcher in the background until it is merged,
   conflicting or red.
3. Conflict: merge `origin/develop` into the branch; never rebase what was pushed. Red check: at most
   two rounds of fixes. Then stop and write down where it is.
4. After the merge: `python3 scripts/gitflow.py done`, then `cleanup <branch> --execute`.

## 5. Finish

Say what landed (pull request and commit), what is blocked and on whom, and the next row of
section 1. If something is half done, write it in the ADR or in the pull request, because the next
session may run on another machine and will not see local notes.
