# Changelog

## [Unreleased]

## [0.11.0] - 2026-12-29

### Added

- Prepare privileged access with `agentenv vault unlock` and restart an
  active 24-hour grant with fresh confirmation using `agentenv vault renew`.
  Both commands require helper revision 5 on macOS. Verified status shows
  the estimated expiry, and the agent skill asks for access before long
  tasks and plans renewals around local availability.

## [0.10.0] - 2026-12-28

### Added

- Store credentials in a local encrypted vault with independent keys for
  ordinary values and privileged sudo or SSH passwords. The first privileged
  use requires Touch ID on macOS or a Windows identity check. A shared
  authorization lasts 24 hours across lock and sleep. Revoke it with
  `agentenv vault lock`.
- Check Windows verification with `agentenv vault preflight`. Windows 11
  prefers Windows Hello. Windows 10 and machines without an available
  Hello device can verify the current Windows account through Windows
  sign-in. Verification works independently of the console on an active
  desktop. New vault keys use machine-local storage for the current user.
- Preview and migrate selected keychain items, check bindings and optionally
  remove matching originals. Upgrade a version 1 vault with
  `agentenv vault upgrade`. Existing providers stay in place until migration.
- Create portable encrypted backups with fresh identity confirmation for
  each backup or export. Restore with new keys and preserve domain labels.
- Rotate master keys with `agentenv vault rotate-key`. The previous encrypted
  file and keys stay available until explicit key retirement. On macOS,
  privileged operations and vault administration require helper revision 4.
  Use `agentenv keychain setup --replace-helper` to upgrade an older helper.

## [0.9.0] - 2026-12-28

### Added

- Preview process injection with `run --plan`, find entries by the variables
  they provide, and diagnose missing settings with `doctor`.
- Initialize a project requirements file and populate missing local settings
  from explicit choices or other profile entries.
- Inspect credential references and shared storage, rename definitions,
  migrate values to the platform store, and rotate stored credentials.
  Migration on macOS requires credential helper revision 3 or later.
  Existing installations can upgrade with `agentenv keychain setup --replace-helper`.
  macOS may ask you to authorize existing items again.
- Limit credentials to fill or stdin delivery, restrict allowed destinations,
  and check expiration and minimum lifetime. Command providers can issue a
  fresh, expiring value on every use.
- Grant a credential to a single launch or pipe it directly to a program's
  standard input.
- Fill saved logins in Chromium, Firefox, WebKit and native macOS and Windows
  applications. The Playwright backend uses a shared browser session and
  requires Node.js 24 or later and a compatible `playwright-core` package.

### Changed

- `credential check --json` reports availability and classified failures.
  JSON checks run command providers with closed input and discarded stderr.
- Desktop capability reports distinguish a locked macOS session from missing
  Accessibility permission.

[Unreleased]: https://github.com/ii999/agentenv/compare/v0.11.0...HEAD
[0.11.0]: https://github.com/ii999/agentenv/compare/v0.10.0...v0.11.0
[0.10.0]: https://github.com/ii999/agentenv/compare/v0.9.0...v0.10.0
[0.9.0]: https://github.com/ii999/agentenv/compare/v0.8.0...v0.9.0
