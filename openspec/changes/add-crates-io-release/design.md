## Design

A protected `vMAJOR.MINOR.PATCH` tag must match every member version and point to a commit reachable from main. The release script derives a topological order from Cargo metadata over an explicit nine-package allowlist, including optional normal dependencies. Workspace packaging verifies interdependent unpublished crates together using Cargo's temporary registry. Tests and builds run without the publishing token. A dedicated environment exposes its token only in the publishing step, which uploads one crate at a time and waits for registry confirmation. An existing exact version is skipped only after comparing its archived source (including VCS metadata, excluding generated lockfile) and verifying the checksum. Any mismatch stops the release. Publishing is not atomic; resume with the same tag.

## Operational prerequisites

Restrict tag creation/update/deletion, restrict the environment to release tags and configure a scoped crates.io token. No release can upload without the token.
