# Review history

This folder is an archive. **It describes the code as it was at each review, not as it is now.** File names, test names and figures in it may no longer match. For the present, read [what is built](../IMPLEMENTATION-STATUS.md) and the [architecture](../ARCHITECTURE.md).

It is kept so that anyone can see which defects were found, how each was fixed and why.

**AI models made some of these reviews.** In Phase 1C, "Review G" is a Google model and "Review C" is a ChatGPT model. Anthropic's Claude also reviewed and changed the code. None of this replaces the independent security review (`SEC-9`) required before live trading.

| Record | Covers |
| --- | --- |
| [Phase 1A](phase-1a-review.md) | Money, order lifecycle, ledger |
| [Phase 1B](phase-1b-review.md) | Broker adapters, feed, pre-market checks |
| [Phase 1C](phase-1c-review.md) | Risk Gate, execution, Halt, Flatten, Paper |
| [Phase 1D](phase-1d-review.md) | Service, command line, history. Includes the open items |
| [Phase 1D sign-off](phase-1d-signoff.md) | Full release verification (`v0.5` / `phase1D`), macOS Keychain & latency evidence, and CLI-first roadmap order |
| [Phase 1F](phase-1f-review.md) | CLI-first operational hardening, `SEC-2`, `SEC-3`, OAuth, Paper delta journal, `ACT-1..5`/`7..12` drills, 10-day soak & `NFR-3` RSS evidence |
| [Phase 1F sign-off](phase-1f-signoff.md) | Phase 1F release verification (`v0.6` / `phase1F`), official 2027 MCX/CDS calendars (`L-5`), Keychain (`L-3`), `Z-1..8`, latency & Phase 1E roadmap handoff |
| [Phase 1E-1](phase-1e-1-review.md) | Desktop terminal core, backwards-compatible IPC, and the Paper order latch. Signed off on 2027-01-02 and merged in pull request 17. [Section 11](phase-1e-1-review.md#11-whole-codebase-maintainability-review-claude-senior-reviewer) is the later maintainability review. Pull request 19 is merged |
| [Codex maintainability review](2027-01-02-codex-maintainability-review.md) | Maintainability findings on `6837fca`, the response, and the re-review |
| [Desktop UI review](2027-01-02-desktop-ui-review.md) | First use of the desktop with Paper orders, and the response |
| [Desktop UI review rounds](phase-desktop-ui-fixes-loop.md) | The 17 review rounds of that response, with every finding, role change and decision |
| [DuckDB trial](phase-1d-duckdb-spike.md) | Build time and size of the optional history store |
| [Test names](test-names.md) | Old and new names of tests and test files |
| [Readiness review](2027-01-readiness.md) | The January 2027 audit of documents, auditability and readiness to open the code |
