# Changelog

## [Unreleased]

### Added

- Preview process injection with `run --plan`, find entries by the variables
  they provide, and diagnose missing settings with `doctor`.
- Initialize a project requirements file and populate missing local settings
  from explicit choices or other profile entries.
- Inspect credential references and shared storage, rename definitions,
  migrate values to the platform store, and rotate stored credentials.
  Migration on macOS uses helper revision 3 to preserve existing items.
- Limit credentials to fill or stdin delivery, restrict allowed destinations,
  and check expiration and minimum lifetime. Command providers can issue a
  fresh, expiring value on every use.
- Grant a credential to a single launch or pipe it directly to a program's
  standard input.
- Fill saved logins in Chromium, Firefox, WebKit and native macOS and Windows
  applications. The Playwright backend uses a shared browser session.

### Changed

- `credential check --json` reports availability and classified failures.
  JSON checks run command providers with closed input and discarded stderr.
- Desktop capability reports distinguish a locked macOS session from missing
  Accessibility permission.
