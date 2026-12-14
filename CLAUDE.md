# CLAUDE.md

Read and follow [CONTRIBUTING.md](CONTRIBUTING.md) before any change: the README rule, the commit conventions, the code review criteria and the pull request checklist.

## Review before a pull request

After the last change, review the whole diff against the code review criteria of CONTRIBUTING.md. Review it again after every change made during the review.

- **No regression in memory, CPU or GPU at rest: this comes first.** Nothing new runs or redraws while the component is idle. When the change touches a service, a loop, a watcher or what a window draws, measure before and after, and put both figures in the pull request description
- Correctness, edge cases and error paths included
- Nothing runs when the feature is off, and defaults are unchanged
- Tests cover the change and pass; README and docs match the code

@CONTRIBUTING.md
