# Public PR CI

Phase 3A, 4I and 4J jobs run on standard GitHub-hosted Ubuntu 24.04. Fork PRs run the existing
acceptance commands without private/same-repository guards, secrets or persistent
checkout credentials. Read-only contents permission and existing timeouts apply.
No shared cache or privileged downstream artifact consumer is introduced.
Actions are pinned by full SHA. All main-target PRs run checks, avoiding pending
required checks on path-filtered changes. Source pushes and synthetic PR merges
must be tracked separately in evidence.

The no-radio Pulse/Docker adapter and accepted Mercury/Rust pins are
unchanged. Passing these checks does not accept unreviewed upstream changes, RF operation
or production security.

Administrators must exclude this repository from every trusted self-hosted
runner group and repository-scoped runner whenever configuration changes. PR workflow edits
can select different runners; current YAML cannot enforce that external boundary.
Local workstations and hardware labs remain deliberate maintainer operations,
never automatic public PR targets.

Protected main requires phase3a, phase4i and auth. Since the UUCP removal
`phase4i` is the gate job of `station-debs.yml`: packages built and installed
and the two-Station OCP mail test passed on amd64 and arm64. One exception: a
pull request whose every changed file (both names of a rename) is under `docs/`
or is a top-level `*.md` passes `phase4i` without the package build and the
two-Station test. Its `changes` job checks first that the pull request's head
is still the commit the run is for; if the head moved, or any read fails, it
does the full run. Pushes to `main` and manual runs always do the full run.
Exact-head hosted validation
and an end-to-end external non-write fork test are separate evidence. The latter
remains unverified; source publication does not imply it passed.

<!-- station #127 evidence: failing changes job, do not merge -->
