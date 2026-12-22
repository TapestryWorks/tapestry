# Release to crates.io

The nine workspace crates are released together at a shared stable SemVer
version, including the CLI/server executables and optional Codex adapter.
The release workflow uses only protected tags and an explicit package allowlist.

## One-time repository configuration

1. In GitHub repository Settings → Rules → Rulesets, create an active tag
   rule for `v*`. Restrict tag creation, updates and deletion to trusted
   maintainers; do not allow arbitrary contributors to create release tags.
2. Create the `crates-io` Actions environment. Allow deployment only from
   `v*` tags. Store a crates.io publish token in its environment secret
   `CARGO_REGISTRY_TOKEN`; limit the token to these packages/publishing
   permissions and use an expiration. On first publication the token must
   allow creation of not-yet-existing names. Do not put it in the repository,
   workflow, shell history, or PR.
3. Do not release from a fork, PR, or unprotected tag. The workflow requires
   the tag commit to be reachable from origin/main; make the tag from the
   reviewed and merged release commit.

## Preparing a release

Change `workspace.package.version` AND each exact internal dependency
version in the root Cargo.toml together. Keep member versions inherited
and internal path dependencies inherited (optional flags may vary).
Exact versions permit a deterministic coordinated release. New publishable
members require an intentional allowlist change and review. Each package includes
a copy of the root Apache-2.0 LICENSE; the release validator checks that the
copies remain identical.

From the repository root run the token-free checks:

```bash
python3 -m unittest discover -s scripts -p 'test_release.py'
python3 scripts/release.py plan --tag v0.1.0
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-features
cargo package --workspace --all-features --registry crates-io
python3 scripts/release.py inspect --tag v0.1.0
```

Use the official crates.io index and a current stable Cargo. Workspace
packaging validates interdependent crates together before publication.
Individual dependent-crate dry runs cannot resolve first-release versions
that have not appeared in the public index. A mirror/source replacement
may interfere with the temporary workspace registry; use an unmodified
Cargo configuration for release verification.

The main `CI` workflow must pass before release. The separate
`macOS CI (optional)` workflow still runs the macOS workspace check on PRs
and main pushes (and can be dispatched manually), but runner delays,
or cancellations do not block the release gate. Investigate actual macOS
build failures before publishing; the release preflight remains mandatory.

After the version PR is merged and the release is approved, a trusted
maintainer can tag and push the exact reviewed commit:

```bash
git switch main
git pull --ff-only
git tag -a v0.1.0 -m "Tapestry v0.1.0"
git push origin refs/tags/v0.1.0
```

The workflow validates the tag, dependency order, formatting, Clippy,
all-feature tests and verifies all package archives without the secret.
Only the publish job's final step receives the environment token; actual
publication runs in order, never from PR CI. No upload is attempted when
the token is missing. Cargo will build verified archives during the
token-free stage, not while the token is exposed.

## Partial publication

crates.io uploads are irreversible and individual packages are not an
atomic transaction. On failure, inspect the workflow and registry, then
rerun the same tag/workflow after resolving the problem. Already present,
non-yanked exact versions with matching archived source and VCS metadata
are skipped; an existing version with different content fails closed.
The generated Cargo.lock can differ with registry resolution and is not
part of source identity. Wrong-repository name collisions, malformed
registry responses and unconfirmed publication stop the release.
Do not retag a different commit, yank an unrelated package or change
versions mid-release. crates.io enforces owner authorization and
immutable version numbers.
