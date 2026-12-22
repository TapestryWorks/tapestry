## Why

Tapestry's internal workspace dependencies currently use only local paths, and releasing nine interdependent crates manually is error-prone. A version tag should start a repeatable release process.

## What changes

- Declare exact, versioned internal dependencies alongside paths and restrict publication to crates.io.
- Add verification and dependency-ordered publication on protected stable version tags that point to main.
- Keep publishing credentials confined to the release environment and support resuming partial releases safely.
