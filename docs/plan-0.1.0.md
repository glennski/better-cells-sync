# Plan for version 0.1.0

**Result:** a Windows client that shows Pydio Cells workspaces in Explorer, loads files when they are opened, mirrors
workspaces on request and uploads changes in the background.

The detailed work packages are the GitHub issues of the milestone
[0.1.0](https://github.com/glennski/better-cells-sync/milestones). This page gives their order. What is built is
described in [architecture.md](architecture.md), how the server behaves in [cells-protocol.md](cells-protocol.md).

## Order

Work from top to bottom. Packages in the same step do not depend on each other.

| Step | Issue | Package |
|---|---|---|
| 1 | #1 | Repository reset, Rust workspace and build pipeline |
| 2 | #2 | cells-client: errors, TLS and discovery |
| 3 | #3 | cells-client: browser login and token handling |
| 4 | #4 | cells-client: tree operations over gRPC |
| 5 | #5, #7 | Block hash and S3 transfers; database and settings |
| 6 | #6, #8 | Search and recycle bin; provider trait and names |
| 7 | #9 | sync-core: remote watcher |
| 8 | #10 | sync-core: reconciler |
| 9 | #11 | sync-core: operation queue and transfers |
| 10 | #12, #13, #14 | Conflicts; mirror provider; Windows provider, part 1 |
| 11 | #15 | Windows provider, part 2 |
| 12 | #16 | Accounts and workspace lifecycle |
| 13 | #17 | Desktop shell |
| 14 | #18 | UI foundation |
| 15 | #19, #20, #21 | Workspaces; overview, activity and search; settings |
| 16 | #22 | Notices, conflicts, stopping and tray popover |
| 17 | #31, #23 | Automatic updates; installer and documentation |
| 18 | #24 | **Test phase 1:** automated tests |
| 19 | #25 | **Test phase 2:** combined run against a real server, release |

## Build first, test at the end

The maintainer decided to implement and build everything first and then to test in one combined run. In steps 1 to 17:

- Every package ends with a build without warnings (see "Checks" in [AGENTS.md](../AGENTS.md)).
- Tests are written with the code and compiled, but only executed from step 18 on.
- Nobody claims in an issue that something works. The wording is "implemented and built".
- Before step 19 the application must not be connected to a workspace that holds the only copy of real files.

Mistakes in the lower layers therefore show up late. Steps 4, 5 and 8 deserve the most care: a wrong metadata field, hash
or decision there affects everything above.

## How to work through a package

1. Read the issue and the sections named under "Read". Open the documentation of every crate you use for the first time.
2. Create the development branch from `0.1.0`.
3. Write types and signatures first and let them compile, then the implementation, then the tests.
4. Go through the steps of the issue one by one and tick them.
5. Run the checks. Read your own diff once against the safety rules in architecture section 5.
6. Merge as described in `AGENTS.md`, comment and close the issue.

If a step is not possible as described, do not improvise around a safety rule and do not leave a silent gap. Write down
in the issue what is in the way, choose the smallest solution that keeps the documented behavior, and update the documents.
If there is no such solution, stop and ask the maintainer.

## Not part of 0.1.0

macOS (0.2.0), Linux (0.3.0), a drive letter or free cache location on Windows, several accounts, selecting single
folders of a workspace, sharing and public links, version history, a code-signed installer.
