# Repository instructions

Better Cells is a desktop client for Pydio Cells, rewritten from scratch in Rust. It uses the operating system's
native cloud file interface, like OneDrive or Google Drive. The legacy Go client is only a source of protocol facts.

## Read first

1. [docs/architecture.md](docs/architecture.md): decisions, crate interfaces, database, reconciliation rules
2. [docs/cells-protocol.md](docs/cells-protocol.md): how the server behaves, including pitfalls that fail silently
3. [docs/plan-0.1.0.md](docs/plan-0.1.0.md): order of work and definition of done
4. The GitHub issue you are working on

If an issue contradicts these documents, the documents win. If the documents are wrong, fix them in the same change and
say so in the issue.

## Branches

- `main` always holds the most current state of the project.
- Every version has a permanent branch named after it: `0.1.0`, `0.2.0`, and so on. It holds the latest state of that
  version and is never deleted, also not after the release.
- Larger features and integrations are built on development branches named `feature/<version>/<topic>`, for example
  `feature/0.1.0/windows-provider`. For other work use a matching type, for example `fix/0.1.0/<topic>`.
- Development branches are temporary. Keep them local if possible. Pushing them to back up work in progress is fine.
  Delete them locally and on the remote once they are merged.
- Create a development branch from its version branch and merge it back there. Then merge the version branch into `main`,
  so `main` is never behind the version in progress. Small changes may go directly onto the version branch.
- A fix for an older version goes onto that version's branch. Apply it to `main` as well if it still matters there.
- Do not rewrite the history of `main` or of version branches.

```sh
git switch 0.1.0
git switch -c feature/0.1.0/windows-provider
# work, commit
git switch 0.1.0 && git merge --no-ff feature/0.1.0/windows-provider
git switch main && git merge 0.1.0
git branch -d feature/0.1.0/windows-provider
```

Commit, push, open pull requests and publish releases only when the maintainer has asked for it.

## Issues and milestones

- Work is tracked in the GitHub issues of `glennski/better-cells-sync`. Each version has a milestone with the same name.
  The first version is `0.1.0`.
- This repository is a fork, and `gh` may pick the upstream project by default. Always pass
  `-R glennski/better-cells-sync`. Never open issues or pull requests at `pydio/cells-sync`.
- Work on one issue at a time, in the order given in the plan. Check that everything under "Depends on" is closed.
- Tick the checkboxes in the issue as you finish them. Close it when its definition of done is met, with a short comment
  that names the commit and anything that differs from the description.
- Create a new issue for problems outside the current one instead of widening it.

## Working on the code

- Prefer the standard library, existing code and platform features over new dependencies. Keep changes small.
- Use the current stable version of a dependency and read its documentation on docs.rs before using it. Do not write
  crate APIs from memory; several crates in use changed their interface recently.
- The safety rules in section 5 of the architecture have priority over everything else. Users trust us with their files.
- No `unwrap`, `expect` or `panic!` outside tests and start-up. Never block a Tokio thread; use `spawn_blocking` for
  SQLite, hashing and file system calls.
- Every `unsafe` block needs a comment stating why it is sound.
- Rust code returns error codes and parameters. Visible text belongs in `locales/en.json` and `locales/de.json`, always in
  both.
- Never log tokens, authorization headers or file contents.

## Checks

For 0.1.0 the maintainer decided to implement and build everything first and to test in one combined run at the end.
Until the testing issues are reached, a change is ready when these pass:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --no-run
npm --prefix apps/desktop/ui run build
```

Write the unit tests an issue asks for together with the code. They only have to compile until the test phase. Report
what you ran, and never claim that something works if it was only built.

## Public repository

Code, issues, commits and documentation are in English and visible to everyone. Do not add credentials, private server
addresses, private design links or local machine paths.

Keep the GPL-3.0 license. Pydio Cells server code is licensed under the AGPL; use it to understand the protocol and do
not copy it.
