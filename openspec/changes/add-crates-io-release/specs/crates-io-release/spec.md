## ADDED Requirements

### Requirement: Protected workspace version release

The release workflow SHALL publish only the approved workspace crates to crates.io from a protected stable version tag whose commit is reachable from main. The tag version MUST match each member and exact internal dependency.

#### Scenario: Invalid or unprotected tag

- **WHEN** the tag is unprotected, has a mismatching version, or points outside main
- **THEN** no package is uploaded

#### Scenario: Valid release preflight

- **WHEN** a protected release tag matches the package versions
- **THEN** the workflow verifies all-feature tests and package archives before receiving the publish token

### Requirement: Resumable publication

The release workflow SHALL publish in dependency order and confirm each upload in the registry before advancing. An existing version may be skipped only if its archived source matches and it has not been yanked.

#### Scenario: Partial release interrupted

- **WHEN** a release is rerun with some packages already present
- **THEN** verified matching packages are skipped and remaining packages can be published

#### Scenario: Token missing or conflicting registry package

- **WHEN** the release token is unavailable or a registry conflict is detected
- **THEN** the release stops without attempting a conflicting upload
