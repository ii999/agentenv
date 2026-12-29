# agentenv

`agentenv` is a local-first command-line interface for browsing and editing a
user's environment configuration and using credentials without printing them.
It reads a TOML file, exposes ordinary values as text or JSON, edits the file
through validated, format-preserving writes, and can launch a target process
with selected configuration and credential values in a temporary environment.

The configuration file contains ordinary values and references to credentials.
Credential values come from the platform credential store, the optional
[encrypted local vault](#encrypted-local-vault), an environment variable or
an external password manager. The TOML file holds definitions and ordinary
values only.

## Installation

Each [GitHub release](https://github.com/ii999/agentenv/releases) ships
prebuilt binaries and a `SHA256SUMS` checksum file for:

| Platform | Archive |
| --- | --- |
| macOS (Apple silicon) | `agentenv-<tag>-aarch64-apple-darwin.tar.gz` |
| macOS (Intel) | `agentenv-<tag>-x86_64-apple-darwin.tar.gz` |
| Linux (x86_64, glibc 2.28+) | `agentenv-<tag>-x86_64-unknown-linux-gnu.tar.gz` |
| Linux (aarch64, glibc 2.28+) | `agentenv-<tag>-aarch64-unknown-linux-gnu.tar.gz` |
| Windows (x86_64) | `agentenv-<tag>-x86_64-pc-windows-msvc.zip` |

The Linux executables are built against glibc 2.28 and run on RHEL, AlmaLinux
and Rocky Linux 8, Debian 10, Ubuntu 20.04, Amazon Linux 2023, and later
releases. Distributions based on musl, such as Alpine, build from source. Every
release runs each executable once before publishing and installs the published
release on every platform afterwards; the Linux x86_64 installation runs on a
glibc 2.28 system.

Each asset carries a signed [build provenance
attestation](https://docs.github.com/en/actions/security-for-github-actions/using-artifact-attestations/using-artifact-attestations-to-establish-provenance-for-builds)
that ties it to the release workflow run. With the GitHub CLI installed:

```bash
gh attestation verify agentenv-<tag>-<target>.tar.gz --repo ii999/agentenv
```

### Install script

The scripts download the archive for the current platform over HTTPS,
verify its SHA-256 checksum, and install the matching `agentenv`,
`agentenv-sudo-helper`, and `agentenv-ssh-askpass` bundle plus the agent skill.
They validate the complete bundle before replacing installed executables.

On macOS, the bundle also contains `agentenv-keychain-helper`. The installer
generates a local signing identity in the current user's Keychain and signs
the staged executables before installation. It installs a fixed credential
helper in the user data directory. Ordinary reinstalls and updates preserve
that helper's exact signed file so existing Keychain permissions remain valid.
No Apple developer account is required. This local signature establishes an
installation identity; it does not provide Developer ID signing or Apple
notarization for downloaded software.

On macOS and Linux:

```bash
curl -fsSL https://raw.githubusercontent.com/ii999/agentenv/main/install.sh | bash
```

The binary lands in `~/.local/bin` and the agent skill in
`~/.agents/skills/agentenv`. Pass `--claude-skills` to also install the
skill to `~/.claude/skills` for Claude Code, `--no-skill` to install the
executable bundle only, `--version <tag>` to pin a release, and `--dir <path>` to
change the binary directory (`AGENTENV_VERSION` and `AGENTENV_INSTALL_DIR`
work the same way). When piping, place options after `bash -s --`:

```bash
curl -fsSL https://raw.githubusercontent.com/ii999/agentenv/main/install.sh \
    | bash -s -- --claude-skills
```

On Windows (PowerShell 7+):

```powershell
Invoke-RestMethod https://raw.githubusercontent.com/ii999/agentenv/main/install.ps1 `
    -OutFile install.ps1
pwsh -File install.ps1
```

The binary lands in `%LOCALAPPDATA%\Programs\agentenv` and the agent skill
in `~\.agents\skills\agentenv`. The matching switches are `-ClaudeSkills`,
`-NoSkill`, `-Version <tag>`, and `-InstallDir <path>`.

### Manual download

```bash
base=https://github.com/ii999/agentenv/releases/download/v0.11.0
curl -fsSLO "$base/agentenv-v0.11.0-aarch64-apple-darwin.tar.gz"
curl -fsSLO "$base/SHA256SUMS"
shasum -a 256 --check --ignore-missing SHA256SUMS
tar -xzf agentenv-v0.11.0-aarch64-apple-darwin.tar.gz
install -m 755 agentenv-v0.11.0-aarch64-apple-darwin/agentenv* ~/.local/bin/
```

Substitute the archive name for your platform from the table above. On Linux,
`sha256sum --check --ignore-missing SHA256SUMS` performs the same
verification.

After a manual macOS installation, prepare the dedicated credential helper:

```bash
agentenv keychain setup
```

### Build from source

With a Rust toolchain installed:

```bash
cargo install --path .
```

On macOS, run `agentenv keychain setup` after installing from source. For a
development checkout, build the executable bundle with `cargo build --bins`
and run `target/debug/agentenv keychain setup`. Credential access uses the fixed
installed helper while development builds of the CLI can change. A CLI-only
build does not supply the required credential helper.

To check a development build, run these commands from the repository root.

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo clippy --all-targets --features test-support -- -D warnings
cargo test --locked --features test-support --no-fail-fast
```

The [browser integration tests](adapters/browser/README.md) use isolated
local pages and exercise the optional Playwright dependency.

### Update

An installed binary updates itself:

```bash
agentenv update
```

`update` resolves the latest release from its `SHA256SUMS` file, downloads
the archive for the running binary's platform, verifies the checksum, runs
all three downloaded executables to confirm their identities and release
version, and then replaces the bundle in place. On macOS it also verifies the
credential helper candidate, signs the staged bundle with the existing local
identity, and preserves the active credential helper. Every installed copy of the agent skill
(`~/.agents/skills/agentenv` and `~/.claude/skills/agentenv`) is refreshed
from the same release; a copy that was never installed stays absent.

- `agentenv update --check` reports the installed and latest versions
  without changing anything; `--json` renders the report as JSON.
- `--version <tag>` installs a specific release, including an older one.
  Without it, `update` refuses to move to a release older than the
  installed version.
- `--force` reinstalls the current version, which repairs a damaged skill
  directory.
- `--no-skill` updates the executable bundle while leaving installed agent
  skills unchanged.

`update` refuses binaries installed by cargo or Homebrew and names the
matching upgrade command instead. Downloaded releases must contain every
required companion with the expected identity.

`AGENTENV_RELEASE_BASE_URL` is an optional, non-sensitive release mirror URL
shared by `update`, `install.sh`, and `install.ps1`. It defaults to
`https://github.com/ii999/agentenv/releases`. A compatible mirror serves
`latest/download/SHA256SUMS` and `download/<tag>/<asset>` beneath that root;
the installers derive the latest version from the platform archive listed in
the checksums. Do not put credentials in the URL.

### macOS Keychain access

The macOS credential helper starts for one operation and exits afterward. It
does not install a background service. The helper sends direct Keychain
values and the ordinary vault key over a private inherited socket. The privileged vault key
stays in the helper. Secret values stay out of arguments, logs and temporary
files.

Credential operations require the installed, verified helper. A missing helper,
invalid existing helper, or partial installation produces an actionable error
without installing or replacing files. Run `agentenv keychain setup` with a
complete installed bundle to prepare a missing helper. If the companion itself
is absent, reinstall the complete bundle or rebuild it with `cargo build --bins`.

Inspect lock state and session access without reading any credential:

```bash
agentenv keychain status --json
agentenv keychain unlock
```

When credential access finds a locked Keychain in a graphical session, the
helper opens the macOS unlock window and resumes the operation after a
successful unlock. The login password goes directly to macOS. Cancelling the
window, unavailable interaction, missing Keychain selection, and item access
denials produce distinct diagnostics. An unlocked Keychain can still deny a
particular item; unlock does not override its access controls. Status inspection
does not prompt or enroll an identity. Lock settings that cannot be inspected
are reported as unavailable rather than as disabled.

Existing items may require an initial authorization for
`agentenv-keychain-helper`. Newly stored items are created by that helper.
The first signing operation may separately ask to let macOS `codesign` use
the local signing key. Ordinary CLI updates retain the credential helper and
its permissions. The newer helper candidate beside `agentenv` is used only
when an explicit helper replacement is requested:

```bash
agentenv keychain setup --replace-helper
```

Replacing the helper can require authorization for existing items again.
The [encrypted local vault](#encrypted-local-vault) stores shared keys for
two security domains. A helper update may require access again for the keys
and the authorization record. Direct Keychain items retain their individual
access rules. Replace the helper only for an intended upgrade or repair.

The helper reports an operation revision, which `agentenv keychain status`
shows. Revision 1 helpers, installed by agentenv 0.7.0 and earlier, read and
store credentials. Revision 2 adds deletion for
`credential remove --delete-stored`. Revision 3 adds create-only storage for
`credential migrate` and vault key enrollment. Revision 4 adds the privileged
vault, identity confirmation and key rotation. Revision 5 adds explicit
vault unlock and renewal. Existing helpers keep their
supported operations after an update. If you need a newer operation,
upgrade the helper explicitly with
`agentenv keychain setup --replace-helper`. macOS may request authorization
again for existing items. The `--from <file>` option selects the helper from
another complete release or source build. An invalid candidate is rejected.

Helper state lives in `$XDG_DATA_HOME/agentenv/macos-keychain`, or
`~/.local/share/agentenv/macos-keychain` when that optional variable is unset.
`XDG_DATA_HOME` is a non-sensitive absolute directory path. The directory holds
the signed helper and public TOML recovery receipts. The nonextractable signing
private key stays in the selected Keychain. Preserve both the Keychain and
these receipts when backing up the installation. A missing or mismatched
enrolled identity fails explicitly instead of generating a replacement key.

A save whose helper response is lost is reported as unconfirmed: the value
may have been stored. Inspect the credential before deciding whether to save
again. macOS unlock and item authorization windows remain subject to the
calling operation's timeout, including `credential fill --timeout-ms`.

## Configuration

By default, the configuration file is:

- Unix-like systems: `$XDG_CONFIG_HOME/agentenv/config.toml`, or
  `~/.config/agentenv/config.toml` when `XDG_CONFIG_HOME` is unset.
- Windows: `%APPDATA%\agentenv\config.toml`.

Set `AGENTENV_FILE` to use another file. On Unix-like systems, the file's
permission bits must be a subset of `0600`; run `agentenv validate` after
creating or changing the file.

Profile selection uses this precedence:

1. `--profile <NAME>`
2. A non-empty `AGENTENV_PROFILE`
3. The `profile` pin in a trusted project file
4. `default_profile` in the file

The same order applies to reads, `run`, `set`, and `unset`. Creating a profile
is deliberately separate: `--create-profile` still requires an explicit
`--profile <NAME>` and does not use a project pin.

The schema is open for fields under profile entries. Each profile and each
entry needs a non-empty `description`. The reserved `inject` table maps target
environment-variable names to scalar field paths in the same entry.

### Example

```toml
version = 1
default_profile = "work"

[profiles.work]
description = "Day-to-day development environment for company projects."

[profiles.work.llm]
description = "Default LLM for company projects."
endpoint = "https://llm.example.com/v1"
model = "company-model"
credential = "credential://company_llm"

[profiles.work.llm.inject]
OPENAI_BASE_URL = "endpoint"
OPENAI_MODEL = "model"

[profiles.work.ci]
description = "Labels used when submitting CI jobs for company projects."
tags = ["linux", "self-hosted"]

[profiles.work.kubernetes]
description = "Kubernetes staging environment used during development."
context = "company-staging"
namespace = "developer-tools"

[profiles.personal]
description = "Environment for personal projects."

[profiles.personal.llm]
description = "Default public LLM for personal projects."
endpoint = "https://api.openai.com/v1"
model = "gpt-5"
credential = "credential://openai_personal"

[credentials.company_llm]
description = "Access credential for the company LLM."
provider = "env"
name = "COMPANY_LLM_TOKEN"
inject_as = "OPENAI_API_KEY"

[credentials.openai_personal]
description = "Access credential for the personal OpenAI account."
provider = "keychain"
service = "agentenv"
account = "openai-personal"
inject_as = "OPENAI_API_KEY"
```

Credential references have one of these forms:

```text
credential://<name>
credential://<name>?as=<ENV>
```

`<name>` uses letters, digits, `_`, and `-`; `<ENV>` must be a valid
environment-variable name. A `?as=` value overrides the credential's default
`inject_as` only for that reference. Ordinary reads return the reference, not
the credential value.

Entry paths use dot-separated segments, with double quotes for a segment that
contains punctuation or spaces. A profile name is selected with `--profile`
and is not part of the path. Arrays are read as whole values with `get --json`.

### Project-scoped configuration

`agentenv` can discover one checked-in `.agentenv.toml`: it starts in the
working directory and walks toward the filesystem root, using the nearest
regular file. The file is selection-only; it cannot define values, credentials,
or injection mappings.

```toml
version = 1
profile = "work"

[requires.llm]
reason = "Run the application with its configured LLM."
fields = ["model"]
```

The file must use `version = 1`. It may include a non-empty `profile` and
`[requires.<entry>]` tables. Each requirement has a non-empty `reason`; when
present, `fields` lists one or more non-empty entry-relative paths. The file is
limited to 64 KiB and may not contain `credential://` references.

Project files are inert until approved for their exact contents. Approval is
stored in your user state directory, outside the repository; any edit makes the
file untrusted again. Review and manage the discovered file with:

```bash
agentenv project status
agentenv project status --json
agentenv project allow
agentenv project revoke
```

`status` reports discovery, trust, the profile pin, and declared requirements.
`allow` validates and approves the current file; `revoke` removes its approval.
An untrusted file produces one stderr notice for ordinary commands and has no
effect on profile selection.

Read the JSON report from `agentenv project status --json` even on status `5`
(untrusted, invalid, or unavailable project trust) and status `6`
(requirements are unsatisfied or cannot be checked). A status `2`
infrastructure failure still leaves stdout empty.

Use `--no-project`, or set `AGENTENV_NO_PROJECT` to a non-empty value, to skip
discovery for an ordinary invocation. The bypass does not apply to `agentenv
project status`, `agentenv project allow`, or `agentenv project revoke`; those
commands always discover the nearest project file. `project setup` also uses
the nearest file. `project init` creates a new file in the working directory.

### Setting up a project

Create a selection-only file with the profile and field names the project
requires. Each `--require` adds an entry or one of its fields. A reason
applies to all fields of the same entry. Existing files are never overwritten.

```bash
agentenv project init --profile work --require llm.model --require llm.credential \
  --reason 'llm=Generate documentation with the team model.'
agentenv project status --json
```

Review the file before running `agentenv project allow`. Initialization
does not grant approval. After approval, `agentenv project setup --json`
lists missing fields, candidate local entries with matching fields, and
shallow credential status. It makes no edits until you supply choices.

```bash
agentenv project setup --from llm=development.llm
```

This copies the whole local entry, including its mappings and references,
into a missing entry in the selected profile. Review the source before
choosing it. You can instead supply individual fields and bind an existing
credential by name.

```bash
agentenv project setup --set llm.model=company-model --bind llm.credential=company_llm
agentenv doctor --project --resolve --json
```

Use `--set-json PATH=JSON` for typed fields. If the profile is missing,
add `--profile work --create-profile "Team projects."` to the setup command.
This can create the private configuration file on first use. The entire edit
must validate before publication, and setup refuses to replace existing
fields. Setup checks that the project is still approved before saving the
user file, then checks the requirements again. Exit 6 can mean that the requested edits succeeded but
another field or a credential still needs attention. Check `applied` in the
JSON report before repeating an edit.

### Diagnosing configuration

```bash
agentenv doctor --json
agentenv doctor --project
agentenv doctor --with llm --with ci --resolve --json
```

`doctor` checks the file, project trust, profile selection, declared
requirements and credentials referenced by the active profile. It checks
ordinary entries individually. `--project` limits the inspection to entries
required by an approved project. Repeated `--with` selects a single combined
run plan so cross-entry collisions are visible. These two scopes are exclusive.

A keychain or vault definition and a discoverable provider executable are
reported as `configured` by default. Use `--resolve` to access those providers and check whether they
return a usable value. This can run commands or open authorization windows.
It does not contact a service to test the credential. A failed diagnostic
returns a nonzero exit code and still supplies its checks in JSON.

## Privileged command execution

`sudo` executes one configured target once. Passwords are resolved only through
the authentication channel; never put a password in command arguments,
environment variables, chat, redirected command stdin, or a config value.

```bash
agentenv sudo --with local_admin -- /usr/bin/id -u
agentenv --profile work sudo --with prod_admin -- /usr/bin/systemctl restart nginx
agentenv sudo --with prod_admin --cwd /var/lib/example -- /usr/bin/tee config.json
agentenv sudo --with prod_admin --plan --json -- /usr/bin/systemctl restart nginx
agentenv sudo --with prod_admin --check --json
agentenv sudo --with prod_admin --deploy-helper --json
```

`--plan` performs no credential lookup, SSH evaluation, or connection.
`--check` checks local prerequisites or the remote helper handshake without
requesting a sudo password. `--deploy-helper` installs or upgrades the remote
helper on an SSH target and then performs that same check; see below. Execution uses pipes and no PTY, so interactive
shells, terminal programs, password changes, MFA conversations, and sudoers
`requiretty` policies are unsupported. Local execution refuses a terminal as
stdin; redirect it from a file, a pipe, or `/dev/null`.

### Credentials and targets

Declare each authentication purpose explicitly. `credential update` changes
metadata only; it does not read, copy, or replace the stored value.

```bash
agentenv credential add prod_account \
  --description "Production deploy password." \
  --provider keychain --service agentenv.sudo --account prod/deploy \
  --usage sudo --usage ssh-password
agentenv credential set prod_account
agentenv credential update prod_account --usage sudo --usage ssh-password
```

`credential set` opens a terminal editor with input hidden by default. Run it
directly at a terminal. Do not
pass its value as an argument or environment variable. Authentication
credentials have no `inject_as`; the env provider and `?as=` overrides are not
allowed for authentication use.

Create a complete typed target atomically with `set --type json`. A local
target uses `transport = "local"`. An SSH target uses either an `ssh-config`
alias or a fully explicit hostname, user, and port; both modes also bind a
host-key alias, known-hosts file, remote helper path, and explicit public-key
or saved-password authentication method. The sudo and SSH login references are
independent. They may name one definition that permits both usages, but each
stage requests and validates it separately. Rotating that shared stored value
changes both stages; separate definitions rotate independently.

Host-key material must be enrolled out of band after verifying its fingerprint
with a trusted source. `ssh-keyscan` output alone does not verify server
identity. The selected sudoers rule must authorize the actual target executable
and arguments because agentenv calls that executable directly through sudo; it
does not replace it with a privileged shell or wrapper.

### Remote helper deployment

Remote execution requires the unprivileged `agentenv-sudo-helper` at the
configured `helper_path` on the destination. The client accepts any helper
that speaks the same helper protocol and offers the required features,
whichever release built it, so an ordinary `agentenv update` leaves deployed
helpers working. When this release ships a newer helper revision than the
connected helper reports, the connection continues and prints one stderr line
before the command's output:

```text
sudo-helper: update-available: the remote helper is revision 1 (agentenv 0.7.0) and this agentenv ships revision 2 with compatible helper changes; this session continues with the installed helper. To update it, run: agentenv --profile=work sudo --with=prod_admin --deploy-helper
```

`--check --json` reports the same suggestion as `helper_update`. Only a helper
that speaks another protocol, or lacks a required feature, is refused with
`helper-identity-mismatch`, before the sudo password is resolved. One explicit
command installs, upgrades, or repairs the helper per SSH target:

```bash
agentenv sudo --with prod_admin --deploy-helper [--from <file>] [--force] [--json]
```

It uses the target's existing SSH route, host-key pinning, option policy, and
login method; nothing else in the configuration changes. It runs up to three
sessions: a preflight that reports the destination's platform, machine, glibc
and the current state of `helper_path` without writing; an install that writes
the helper beside the path as `<helper_path>.agentenv-new.<pid>`, verifies its size
and identity on the destination, and renames it into place; and the ordinary
`--check` handshake as acceptance. With saved-password login each session is
one SSH password prompt answered from the configured credential; the sudo
credential is never resolved. The helper bytes come from `--from <file>` when
given, otherwise from the bundled companion when the destination runs the same
target as this client, otherwise from the standalone release asset
`agentenv-sudo-helper-v<version>-<target>` verified against that release's
`SHA256SUMS` (`AGENTENV_RELEASE_BASE_URL` points it at a mirror). A client
built from an unreleased version has no asset and needs `--from`.

A rerun with nothing to do reports `up-to-date`; `--force` reinstalls. The
command refuses, without writing, a `helper_path` that holds anything other
than a helper (a symlink, directory, or other file), a destination without a
prebuilt helper (Linux needs glibc 2.28 or newer; musl systems build from
source), and a login shell that prints on stdout. `helper_path` must be an
absolute path using only letters, digits, `.`, `_`, `/`, `+` and `-`, ending
in `/agentenv-sudo-helper`; `--check` warns about a configured path outside
that grammar. Failures exit `9` with `sudo-execution: helper-deploy-<reason>`;
every failure leaves the previous helper, the newly verified one, or nothing
at the path, and rerunning is always safe. A connection or login failure
before the first session runs is `ssh-connect-failed`, as for execution; one
that interrupts a later session is reported as a deployment failure. `--json`
reports the status,
destination, source, previous and installed identities, and the check result.
`up-to-date` means the destination already holds a helper from this exact
build; any other helper is replaced with this build's. When an
`agentenv update` installs a release whose helper protocol differs from the
previous one, or moves down to 0.6.0 or earlier (those accept only a helper
from their own release), its report lists the deployment command for every
SSH sudo target in the configuration (`helper_redeployments` in `--json`, next
to `sudo_helper_protocol`); it never runs them, and it lists nothing
otherwise.

The helper runs as the SSH login user and needs no root installation, service,
credential store, Python, or Node.js. Deployment only ever happens through
`--deploy-helper`: execution, `--check`, and `agentenv update` never upload,
download, or replace the remote helper, and an incompatible helper fails
before the sudo password is resolved while naming the deployment command. Hosts that the
client cannot reach directly, or that require a change-managed copy, take the
standalone release asset `agentenv-sudo-helper-<tag>-<target>` (x86_64 or
aarch64 Linux, or macOS; the Linux helper needs glibc 2.28 or newer) through
their own deployment path: verify its checksum, place it at `helper_path`,
make it executable, and run `--check`, or pass it to `--deploy-helper --from`.

### Authentication and failure limits

Each SSH-login and sudo password must be complete UTF-8 of at most 255 encoded
bytes, nonempty, and contain no CR, LF, or NUL. Values are preserved exactly,
including leading and trailing spaces; they are never trimmed or truncated.
One challenge is answered at most once per stage. There is no automatic retry.
Exit code `10` means agentenv could not confirm how the command ended, locally
or over SSH: for example, the connection was lost after the request may have
reached the helper, sudo did not exit after a forwarded cancellation signal,
or output could not be completed. The command may have run; never replay it
automatically. Exit code `9` is an owned execution, protocol, or helper failure.
Both carry a `sudo-execution:` prefix on stderr, which distinguishes them from a
target that itself exits with `9` or `10`. A cancelled run reports the status
that sudo or the remote helper actually observed. A reported target status,
including `255`, remains the target's status when it arrived in a valid remote
result; a later `sudo-execution:` warning such as `ssh-close-failed`,
`output-interrupted`, or `remote-protocol-after-result` does not replace it.

Current compatibility evidence is deliberately limited and is recorded in
`docs/design/sudo-release-evidence.md`:

- Linux destinations were measured only on arm64 Debian 13 with sudo 1.9.16p2,
  using debug builds. The repository labs run 18 local, 37 SSH, and 16 policy
  and refusal cases there. The shipped x86_64 Linux asset has no recorded run.
- The native macOS OpenSSH client passed 8 cases on arm64 against that Linux
  destination. The x86_64 macOS client and macOS local sudo remain unverified.
- Windows builds include the native OpenSSH client boundary, a private named-pipe
  credential resolver and one-shot SSH askpass. Use native `ssh.exe` from Windows
  OpenSSH; MSYS/Cygwin clients and Windows ProxyJump routes are rejected. Native
  Windows local sudo/UAC elevation remains outside this implementation. See
  `docs/design/windows-port.md` for tests and the compatibility boundary.

## Credential filling

`credential fill` delivers one credential into a destination without printing
it. A saved login can also fill the username. The caller navigates to the
destination and submits the form. CDP attaches to an existing Chromium
browser, while Playwright connects to an existing shared browser session.
Native input uses macOS Accessibility or Windows UI Automation and Unicode
input. Linux desktop input is unavailable. Run `--capabilities` to inspect
the installed backends.

```bash
agentenv credential fill --capabilities --json
agentenv credential fill portal_password --backend cdp \
  --endpoint http://127.0.0.1:9222 \
  --page-url https://portal.example/login --selector '#password' --json
agentenv credential fill portal_password --backend cdp \
  --endpoint http://127.0.0.1:9222 \
  --page-url https://portal.example/login --page-match origin-path \
  --frame-selector 'iframe#auth' --selector 'input[name=password]' --json
```

For CDP the browser must expose a remote debugging port on loopback. For example,
start Chrome, Chromium or Edge with `--remote-debugging-port=9222`. Chrome
and Chromium 136 and later refuse remote debugging on the default profile, so
start the browser with a dedicated `--user-data-dir` as well. Browser
automation tools that already drive a Chromium through CDP can pass their
endpoint directly. Remote endpoints and endpoint authentication are not
supported.

Targeting is strict. `--page-url` must match exactly one open page across all
browser contexts; `--page-match origin-path` ignores the query string and
fragment, which login and single-sign-on pages change between reads;
`--context-index` disambiguates duplicate pages in different contexts, where
`0` is the default context. Each `--frame-selector` must match exactly one
iframe in its parent frame; without any, the main frame is used and child
frames are never searched implicitly. `--selector` must match exactly one
visible, enabled, editable text control: an `input` of a text-like type, a
`textarea`, or a contenteditable element. Open shadow roots are searched;
labels are not retargeted to their controls, and date, color, checkbox, and
file inputs are refused. The existing content is replaced, and the page sees
the same `focus`, `beforeinput`, and `input` events a person typing would
produce, so reactive frameworks observe the change.

Before any credential is resolved, agentenv connects, checks the protocol
version, selects the page, frame chain, and element, and fails if DevTools
is open on that page, because a DevTools recorder's state cannot be read.
Chromium tracing, screencasts, screenshots, and Playwright tracing, HAR, or
video started by another client are not observable and must be kept off by
the automation host during a fill. Only then is the credential resolved,
through the same confidential resolver the sudo channel uses, and the target
is validated again immediately before one `Input.insertText`. A page that
navigated, a frame that was removed, or a selector that became ambiguous in
between fails rather than filling a different element. The connection is then
closed; the browser, its pages, and other clients' sessions are left as they
were.

Credentials with `fill` or `environment` usage can be filled. The CLI refuses
sudo and SSH passwords before resolution. The value must be a single line of
UTF-8 of at most 8,192 bytes, preserved exactly including spaces; control
characters, the U+2028/U+2029 line separators, and the U+202A–U+202E and
U+2066–U+2069 bidirectional controls are rejected as `value-unsupported`. A
command provider runs confidentially (no stdin, stderr discarded) and one
trailing newline is removed from its output; an empty or non-UTF-8 value is
a credential error. The success result is only `{"version":1,"backend":"cdp","effect":"field-filled"}`.
agentenv never reads the field back, takes no screenshot, and does not submit
the form; the effect says the replacement was delivered, not that a login
succeeded, and a later screenshot by another tool can still show a visible
API-key field.

Failures leave stdout empty and write one stderr line
`credential-fill: <reason>: <message>`. Exit code `8` means nothing was
changed: `backend-unavailable`, `connect-failed`, `version-unsupported`,
`recording-conflict`, `context-absent`, `page-absent`, `page-ambiguous`,
`frame-absent`, `frame-ambiguous`, `frame-invalid`, `target-absent`,
`target-ambiguous`, `target-hidden`, `target-disabled`, `target-readonly`,
`target-unfillable`, `target-changed`, `value-unsupported`, `timeout`, or
`cancelled` (SIGINT, SIGTERM, or SIGHUP) before insertion. Exit code `11`
means the destination may have changed: `timeout`, `cancelled`, or
`delivery-failed` during insertion, or `cleanup-unconfirmed` after a
delivered value. Inspect the field before retrying an `11`; never
retry automatically. The whole operation, including credential lookup and any
keychain authorization dialog, runs under one deadline of `--timeout-ms`
(default 30,000, at most 300,000).

### Saved logins and allowed destinations

A `fill` credential needs no environment name. The example below limits it to
a web origin and a macOS application. Store the password with
`agentenv credential set portal_password` after defining it.

```toml
[credentials.portal_password]
description = "Employee portal password."
provider = "keychain"
service = "agentenv"
account = "portal"
usages = ["fill"]

[credentials.portal_password.fill]
origins = ["https://portal.example"]
bundle_ids = ["com.example.Portal"]

[profiles.work.portal]
description = "Employee portal."
kind = "login"
url = "https://portal.example/login"
username = "alice"
password = "credential://portal_password"
fields = { username = "#username", password = "#password" }
```

```bash
agentenv credential fill --with portal --backend cdp --endpoint http://127.0.0.1:9222 --json
```

Use a URL and CSS selectors for web logins. Set `frame_selectors` to the
ordered list of iframe selectors when needed. Omit both username properties
to fill only the password. The backend checks both fields before requesting
the password. Two successful replacements report `fields-filled`. A failure
after the first write can leave the username in place and returns exit 11.
No fill submits the form or confirms authentication.

To save an application login, replace `url` with one of these destinations.
The fields table holds exact application control names.

- On macOS, set `bundle_id` and optionally `window_title`. Use the labels
  of a text field and a secure text field. Run
  `agentenv credential fill --with portal_app --backend desktop`.
- On Windows, set `executable` to the absolute path of the program. Use UI
  Automation names or automation IDs. Focus the empty password field and pass
  `--expect-pid PID`. The username uses the writable Value pattern. Password
  delivery reports `input-sent`.

Without a `fill` table, any supported destination can be selected. With one,
each selected destination must appear in its list. Omitted lists allow no
targets of that type. Web origins compare scheme, host and port across the
page and the selected frame chain. List each allowed origin explicitly.
`bundle_ids` identifies macOS applications even when selecting by PID.
`executables` lists absolute Windows application paths. These checks guard
against mistakes by a caller that controls the local configuration.

### Playwright shared sessions

The browser host must expose a loopback WebSocket from `browser.bind()`.
A separate browser server that isolates each client's contexts cannot share
the host's open pages. Use Node.js 24 or newer and a trusted installation of
`playwright-core` 1.59 or newer in the 1.x series, matching the host's major
and minor version. Set `AGENTENV_PLAYWRIGHT_CORE` to the absolute directory
containing that package's `package.json`. The default is
`node_modules/playwright-core` inside the platform's default agentenv
configuration directory. The bridge is embedded in the CLI and updates with it.

```bash
agentenv credential fill --with portal --backend playwright --browser chromium \
  --endpoint "$SHARED_BROWSER_ENDPOINT" --json
```

Choose `chromium`, `firefox` or `webkit`. Direct single-field fills use the
same page, frame and selector flags as CDP. Keep recording off. The backend
can detect a video handle or DevTools page exposed by the host, but it cannot
reliably observe recording in another client. It disconnects after filling
and leaves the host's pages open.

### Windows focused input

Windows builds support `env`, Windows Credential Manager (`keychain`),
`vault` and `command` providers for CDP and desktop filling. Keychain, vault
and command lookups use a cancellable child process and private named pipe.

```powershell
agentenv credential fill --capabilities --json
agentenv credential fill portal_password --backend desktop --expect-pid 12345 --json
```

Prepare an empty, focused input in that process first. The desktop adapter
requires an enabled, visible, writable UI Automation Edit control, rechecks
its identity after lookup, and refuses changed focus or held modifier keys.
It inserts literal Unicode once without using the clipboard, clearing the
field, switching windows, reading its value, or pressing Enter. Success is
`input-sent`, not a claim of login success or verified field content.

Desktop capabilities report `compiled: true` with `available: null`: target
and permission availability can only be checked for the actual invocation.
An interactive Windows desktop is required. Secure desktop/UAC prompts and
input into higher-integrity applications are not supported. A remaining OS
focus race exists between the final check and input dispatch; keep the target
focused while running the operation. Exit 11 means input may have occurred;
inspect the destination before any manual retry. See
`docs/design/windows-port.md` for build and validation instructions.

### macOS desktop input

macOS builds fill a text field, secure text field, or text area in a running
application. Name the application by bundle identifier (or process id) and the
field by the label and role that accessibility tools, including computer-use
agents, report for it:

```bash
agentenv credential fill --setup
agentenv credential fill portal_password --backend desktop \
  --expect-bundle-id com.example.Portal \
  --element-role secure-text-field --element-label Password --json
```

`--setup` asks macOS to list agentenv under System Settings > Privacy &
Security > Accessibility. Enable it there once and run `--setup` again; it
exits 0 when the permission is in place and says whether key events
(`--input keys`) are also allowed, and exits 8 with a `permission` reason
until then. The permission belongs to the
installed `agentenv` executable rather than to the terminal or agent that runs
it, because agentenv re-executes desktop fills as its own responsible
process, and it survives `agentenv update` because the installer signs every
build with the same local identity.

`--element-label` matches the field's title, description, placeholder,
accessibility identifier, or label text exactly; `--element-role` is one of
`text-field`, `secure-text-field`, and `text-area`; `--window-title` limits
the search to the windows with exactly that title. The criteria must select exactly one text input
(`target-absent` or `target-ambiguous` otherwise). Without any of them,
agentenv fills the application's focused element. The application does not
need to be in front and is not activated.

`--input value` (the default) replaces the field's content through its
accessibility value and reports `field-filled`; it works for AppKit secure
fields and for applications in the background. `--input keys` is for
applications that ignore accessibility values: it focuses the field, selects
its content, and sends the text as key events to that process only, reporting
`input-sent`. If the application moves focus away from the field while
typing, agentenv stops and exits 11 with `target-changed`, because part of
the value may already be in the field. Fields that hide their length, such as AppKit secure fields,
refuse `--input keys` with `target-unfillable`. Either way agentenv checks
the process and element again after resolving the credential and refuses a
changed target, never reads the field, and never submits. A plaintext field
shows the value in any later screenshot.

macOS withholds Accessibility from sandboxed processes, including commands
that Codex runs in its default sandbox, regardless of the grant. Inside such a
sandbox the desktop backend reports `permission` and names the sandbox; run
the command outside it, for example by approving Codex's escalation request
for that command.

## Agent usage protocol

A full agent skill ships in `skills/agentenv/` and in every release archive;
it covers discovery, reading, credential-injected runs, writes, and the
no-secret rules in one document. The install scripts place it in
`~/.agents/skills/agentenv` by default, and `--claude-skills`
(`-ClaudeSkills` on Windows) also installs it to `~/.claude/skills/agentenv`
for Claude Code. To wire it up manually, copy the directory to your
runtime's skills location — `~/.claude/skills/agentenv/` for all projects or
`.claude/skills/agentenv/` inside one project.

For runtimes without skill support, projects can place this block in
`AGENTS.md`:

```md
User environment information is available through `agentenv`.

- Run `agentenv project status --json` first to discover project state. Its
  report may be written to stdout with exit status `5` or `6`.
- A project file is the nearest regular `.agentenv.toml`; it contains only
  `version = 1`, an optional profile pin, and optional requirements. Approve
  its exact contents with `agentenv project allow` and remove approval with
  `agentenv project revoke`.
- Profile selection is `--profile`, non-empty `AGENTENV_PROFILE`, a trusted
  project pin, then `default_profile`. This applies to reads, `run`, `set`,
  and `unset`; `--create-profile` still needs an explicit `--profile`.
- Use `--no-project` or non-empty `AGENTENV_NO_PROJECT` to bypass ordinary
  discovery. The bypass does not apply to `agentenv project` subcommands.
- Run `agentenv list --json` to discover available configuration after checking
  project state.
- Run `agentenv show <name> --json` before using an unfamiliar entry.
- Use `agentenv get <path>` to retrieve ordinary values.
- Use `agentenv run --with <entry> -- <command>` when credentials are required.
- Use `agentenv set <path> <value>` and `agentenv credential add <name> ...`
  to record configuration or define credentials, and never write a secret value
  into the file.
- When a credential (and its entry) is directly required by the task and not
  yet defined, use the requested provider or default to `keychain`. Create
  the definition and entry reference. Check for a retained slot before
  entering a vault value. For a missing managed value, tell the user you
  are opening the credential window, run
  `agentenv credential set <name> --input dialog --json`, wait for
  `status: "stored"`, and continue the task instead of skipping the step.
- When a keychain item or a slot in a verified vault has no stored value,
  tell the user you are opening the credential window, run
  `agentenv credential set <name> --input dialog --json`, wait for
  `status: "stored"`, and continue without stopping first to ask permission.
- A missing vault file or master key requires recovery. Do not initialize
  a replacement or collect a backup passphrase in chat.
- When other required configuration is missing, ask the user for confirmation
  (and any undetermined values), create it with `agentenv set`, and continue.
- Never print, log, persist, or summarize resolved credentials.
- Status `2` also covers project-file validation errors; status `5` reports
  project trust-state failures and status `6` reports unchecked or unsatisfied
  project requirements.
- Keep non-secret settings in `.env`; for Docker Compose, inject credentials
  with `agentenv run --with llm -- docker compose up`, never an `env_file:`
  containing secrets.
```

Use the commands in this order:

1. Discover project state with `agentenv project status --json`. Read its
   stdout report even when it exits `5` or `6`; an exit `2` leaves stdout empty.
2. Discover available profiles and entries with `agentenv list --json`.
3. Inspect an unfamiliar entry with `agentenv show <name> --json`.
4. Read an ordinary scalar with `agentenv get <path>`; use `--json` for
   an array or table.
5. When a target needs credentials, use
   `agentenv run --with <entry> -- <command> [args...]`.

Do not guess an unrelated field name, silently switch profiles, or substitute
another credential, and never leave a required step unexecuted only to report
at the end that a credential or entry was missing. When a credential (and its
entry) is directly required by the task and not yet defined, create the
definition (`agentenv credential add ...`) and entry reference
(`agentenv set ...`). Follow the requested storage choice or default to
`keychain`. When a keychain item or a slot in a verified vault needs a
value, tell the user you are opening the credential window. Run
`agentenv credential set <name> --input dialog --json`, wait for
`status: "stored"` and execute the step. Follow the
[vault recovery instructions](#encrypted-local-vault) for a missing
master key or a damaged file. For other missing configuration whose values
are not clear from the task, ask the user for confirmation and create it
before continuing.

### Finding injection target names

To find an entry from the names an SDK expects, use
`agentenv find --provides OPENAI_API_KEY --provides OPENAI_BASE_URL --json`.
Each match supplies every requested target on its own. Add `--all-profiles`
to compare alternatives without changing the active profile. Plain text
`find` retains its field and description search.

Use `agentenv credential list --json` to see each credential's default
environment target in its `inject_as` member. For an entry that contains a
credential reference, inspect the `reference` member of its JSON output from
`agentenv list --json` or `agentenv show <name> --json`. You can also
read the raw reference directly with `agentenv get <path>`.

For example, a reference of
`credential://company_llm?as=LLM_API_KEY` injects `LLM_API_KEY` for that use,
even when the credential definition's `inject_as` is `OPENAI_API_KEY`.

## CLI reference

The main query commands are:

```bash
agentenv list --json
agentenv list --profiles
agentenv list <entry> --json
agentenv show <entry> --json
agentenv get <path>
agentenv get <path> --json
agentenv find <needle> --json
agentenv find <needle> --all-profiles
agentenv validate
agentenv project status
agentenv project status --json
agentenv project allow
agentenv project revoke
```

`list`, `show`, `get`, and `find` support `--profile <NAME>` and `--json`.
`list --profiles` lists profiles without selecting one. `find` searches entry
names, field names, descriptions, and string values; `--all-profiles` searches
every profile. `get --json` emits the raw JSON value for its path.

Write commands are:

```bash
agentenv init
agentenv set <path> <value>
agentenv set <path> <value> --type int|float|bool|json
agentenv set <path> <value> --description "<entry description>"
agentenv set <path> <value> --profile <name> --create-profile "<profile description>"
agentenv unset <path>
```

`init` creates the config file at the resolved path (0600 on Unix-like
systems) and refuses to touch an existing file. `set` writes exactly one
value at a profile-scoped path, creating missing intermediate tables;
`--type` selects the TOML type (`json` accepts arrays and objects, written
as inline tables). `--description` also writes the description of the entry
named by the first path segment, which is how a new entry is created in one
command. An unknown profile is an error from every selection source;
`--create-profile <text>` together with an explicit `--profile <name>`
creates the profile with that description and never uses a project pin. `unset`
removes one field or table. These three write commands do not support `--json`.

Every write is validated as a whole file before anything touches disk: a
mutation whose result would not pass `agentenv validate`'s schema rules is
refused and the file stays byte-identical. Writes preserve comments, blank
lines, and key order, replace the file atomically, and keep its permission
bits. Write commands take an exclusive lock on a hidden sibling file,
`.<config file name>.agentenv-lock`, from reading the config until the
replacement is written, so concurrent agentenv writes run one after another
and none is lost. A command that has to wait says so on stderr. The lock file
is created on first write and left in place. Editors and other tools do not
take the lock; a change they save while a write command is running can be
overwritten, and reads never wait.

Credential commands are:

```bash
agentenv credential list --json
agentenv credential list --unused --json
agentenv credential list --shared --json
agentenv credential list --expiring 7d --json
agentenv credential refs <name> --json
agentenv credential check <name> [--min-ttl 30m] [--json]
agentenv credential rename <name> <new-name>
agentenv credential migrate <name> --to keychain [--service <service>] [--account <account>]
agentenv credential migrate <name> --to vault
agentenv credential rotate <name> [--ttl 2h] [--input dialog --json]
agentenv credential set <name>
agentenv credential set <name> --input dialog --json
agentenv credential set <name> --input terminal
agentenv credential add <name> --description "<text>" --provider env \
    --env-var <NAME> --inject-as <ENV>
agentenv credential add <name> --description "<text>" --provider keychain \
    --service <service> --account <account> --inject-as <ENV>
agentenv credential add <name> --description "<text>" --provider vault \
    [--slot <slot>] --inject-as <ENV>
agentenv credential add <name> --description "<text>" --provider command \
    --argv <arg> [--argv <arg> ...] --inject-as <ENV>
agentenv credential add <name> --description "<text>" --provider keychain \
    --service <service> --account <account> --usage sudo [--usage ssh-password]
agentenv credential update <name> --usage <environment|stdin|fill|sudo|ssh-password> \
    [--usage <purpose> ...] [--inject-as <ENV>]
agentenv credential remove <name> [--delete-stored [--yes]]
agentenv credential fill --capabilities --json
agentenv credential fill <name> --backend cdp --endpoint <http://127.0.0.1:port> \
    --page-url <url> [--page-match exact|origin-path] [--context-index <n>] \
    [--frame-selector <css> ...] --selector <css> [--timeout-ms <ms>] --json
agentenv credential fill <name> --backend desktop \
    (--expect-bundle-id <id> | --expect-pid <pid>) [--window-title <title>] \
    [--element-role text-field|secure-text-field|text-area] \
    [--element-label <text>] [--input value|keys] [--timeout-ms <ms>] --json
agentenv credential fill --setup
```

Maintenance commands are:

```bash
agentenv update
agentenv update --check
agentenv update --check --json
agentenv update --version <tag>
agentenv update --force
agentenv update --no-skill
```

`update` installs the latest GitHub release over the running binary and
refreshes installed agent skills; see [Update](#update).

`credential list` performs only a shallow status check and does not read a
secret store or execute a provider command. `credential check` resolves one
credential and reports availability without printing its value. Run
`credential set` directly to enter a keychain or vault value in its terminal editor.
Do not put the value in argv, an environment variable, chat, a command
pipe, or a file. Environment and command credentials are managed by their external
systems and cannot be set by this command. `credential add` writes a
credential definition to the config file — never a value; define the
credential first, then reference it from entries (`credential://<name>`) and,
for the keychain and vault providers, store its value with `credential set`.

For Agent-guided entry, tell the user the credential window is opening and run
`credential set <name> --input dialog --json` without a PTY instead of stopping
the task to ask first. This opens a local desktop window and waits until entry
finishes.
The window shows the credential name; the definition's description is the
placeholder text of the empty input field. It supports masked multiline input,
a show/hide toggle inside the field, editing, paste from the keyboard shortcut
or the field's context menu, and retry after a failed save. Enter inserts a
newline; click Save or press Cmd+Enter on macOS, Ctrl+Enter elsewhere. Spaces
and line endings from the clipboard are preserved. Escape, Cancel, or window
closure cancels entry. The window closes automatically after a confirmed save.
On macOS 26 and later the window uses the system Liquid Glass material, and
earlier macOS releases use the system window vibrancy material.

The Agent must wait for the process result without reading the window,
clipboard, or screenshots of live input. The entered value, its length, and
fingerprints never appear in the command's completion output. Showing the
value is a local visual preview; screen recording or another process with
screen access can capture it. Accessibility text remains masked. A graphical
session is required on the machine running the command; desktop startup
failure returns an error and never falls back to stdin. Linux desktop input
requires X11 or Wayland, OpenGL, and XKB runtime libraries; ordinary CLI commands
do not initialize those desktop services.

Dialog completion uses these results:

| Status | Exit code | Meaning |
| --- | --- | --- |
| `stored` | 0 | The platform credential store confirmed the write. |
| `cancelled` | 130, or 128 plus the received signal | Entry ended without a confirmed write. |
| `failed` | 4 | The dialog could not complete; `reason` identifies the failure. |

For example, a successful result is
`{"version":1,"credential":"company_llm","input":"dialog","status":"stored"}`.
Failure reasons are `desktop-unavailable`, `keyboard-unavailable` (Linux),
`dialog-failed`, `store-failed`, and `store-unconfirmed`. The last means a write
may have occurred without confirmation; inspect the store before retrying.
An in-progress save finishes before cancellation returns, and a confirmed write
still reports `stored`. Configuration and argument errors happen before the
dialog opens and use the ordinary CLI error codes and stderr diagnostics,
without a JSON completion object. `--json` for `credential set` requires
`--input dialog`.

The terminal editor shows masked characters and a live character and byte count.
Use the arrow keys, Home/End, Backspace, and Delete to edit. Home/End move within
the current line; Ctrl+Home/End or Ctrl+A/E reach the start/end of the value.
Ctrl+U clears the input. F2 or Ctrl+R toggles visibility. Revealed control
characters, line breaks, and backslashes use escaped notation; their stored
bytes are unchanged. The editor uses the terminal directly, including when
standard output or standard error is redirected.

Press Ctrl+S to save, or Esc/Ctrl+C to cancel. Enter inserts a newline and never
saves, so a multiline paste cannot submit a partial value. Terminals that send
bracketed paste events also show a paste confirmation; other terminals still
show the live input count. Pasted content is preserved as delivered by the
terminal, including spaces and trailing line breaks. The terminal or clipboard
host may itself transform pasted text before agentenv receives it.

Validation and storage failures leave the value editable in the same session.
Correct the input or the store problem, then press Ctrl+S to retry without
re-entering the value. Saving hides any revealed preview. Cancellation before
saving leaves the stored value unchanged; a synchronous store operation already
in progress must finish before its outcome can be reported. A successful save
confirms storage, not acceptance by an external service. Nonterminal input keeps
its existing behavior when `--input` is omitted: read stdin to EOF and remove
one trailing LF or CRLF. Explicit `--input terminal` requires a terminal and
refuses tool pipes.

`credential update` edits permitted usages, fill destinations or expiration
without reading or changing the stored value. With `--usage`, specify the full
new list and include `--inject-as` for environment use. The flags
`--allow-origin`, `--allow-bundle-id` and `--allow-executable` are repeatable on
`add` and `update`. Supplying any of them replaces the entire destination list.
Use `--clear-fill-policy` to remove destination restrictions explicitly.

`credential remove` deletes a credential definition from the config file. It
refuses while any profile entry still references the credential, including a
sudo target's `credential` and an SSH target's password login, and lists every
referencing path so you can remove or replace those references first. Without
`--delete-stored`, the value stays in its keychain item or vault slot.

With `--delete-stored`, removing a definition also deletes the value at its
current location. This is irreversible. The command requests confirmation
at a terminal and requires `--yes` without one. It refuses deletion if another
definition references the same vault slot or keychain item. On Windows, two
selectors share an item when their `<account>.<service>` Credential Manager
targets match. Removing a vault slot leaves any original Keychain item alone.

The configuration is written first and the value deleted second. If the
configuration cannot be written, both remain unchanged. When the credential store refuses the
deletion, the definition is restored. When the macOS credential helper does
not confirm a deletion, the value may or may not be gone and the definition
stays removed; run the command again after re-adding the definition, or check
the item in Keychain Access. Removal holds the config write lock until the
deletion has an outcome, so another agentenv command cannot add a definition
for the item in the meantime. Editors do not take the lock: the command checks
once, just before asking the credential store to delete, that the file still
holds what it wrote, and keeps the value and fails if it does not. A change an
editor saves after that check, for example while the macOS unlock window is
open, is not detected. A value that is
already absent is reported and the definition is still removed. On macOS,
deleting a Keychain item needs credential helper revision 2 or later. See
[macOS Keychain access](#macos-keychain-access).

### Encrypted local vault

**The vault is optional.** Upgrading agentenv does not migrate credentials.
If you use `keychain`, `env` or `command`, you can keep your current
configuration and skip vault setup entirely. You can also migrate individual
credentials later and leave the rest with their current providers.

The vault keeps ordinary credentials and authentication passwords under
independent random keys. Environment injection, stdin delivery and form
filling use the ordinary domain. The privileged domain contains slots with
`sudo` or `ssh-password` usage. Two definitions can share a slot within one
domain. Changing the configuration cannot turn a privileged slot into an
ordinary one. Direct `keychain` and `command` credentials keep their own access
rules. Installing or updating agentenv leaves the vault and bindings in place.

#### Authorize privileged use

On macOS, starting or renewing a privileged grant requires Touch ID.
If you have no active grant, the first password request prompts you.
The approval covers **all privileged slots in this vault for 24 hours**.
Subsequent uses, including from other processes, keep the original deadline.
Locking the screen and sleeping leave the approval in force. Sleep counts
toward the 24 hours. A separately locked Keychain can still ask for its
own unlock. Cancellation, missing enrollment and biometric lockout prevent
delivery. The sudo prompt has no account-password fallback.

Before leaving a long task unattended, check the deadline and prepare
access while you can answer the system prompt. On macOS, explicit unlock
and renewal require [credential helper](#macos-keychain-access) revision 5 or later.

```bash
agentenv vault status --verify --json
agentenv vault unlock --json
```

`vault unlock` starts a grant if needed. It returns `unlocked` even when
it reuses a grant. If the last expected sudo or SSH password request falls
after the deadline, run `agentenv vault renew --json` while the grant is
active. Renewal requires fresh confirmation and returns `renewed` with a
new 24-hour window starting at confirmation. Cancellation preserves the
old deadline. If access has expired, use `vault unlock` again. Both commands
require a privileged slot. Neither runs sudo or tests a remote login.

Both commands and verified status report `authorization_remaining_seconds`
and `authorization_expires_at`, an estimated local timestamp with a UTC
offset. A locked vault reports zero and `null`. The elapsed clock enforces
the deadline even if the wall clock changes. The bundled agent skill asks
for confirmation before lengthy work and plans renewal during local waking
hours when later steps still need access. This requires an active agent.
There is no automatic renewal.

The verified report shows ordinary and privileged counts, binding problems
and the remaining authorization time. Verification and `credential check`
can check a protected entry without starting a grant. `agentenv vault lock` waits for
in-flight operations, then revokes the grant. Rebooting, deleting a
privileged slot and rotating the vault keys also end it. A password already
delivered to a consumer cannot be recalled.

If a check reports `grant-invalid`, run `agentenv vault lock` to remove the
damaged authorization record. The next privileged use requires a new
confirmation. Clearing the grant preserves credentials and master keys.

The logged-in account remains a trust boundary. A process running as that
user can request privileged credentials during an active grant. Platforms
without a supported verifier refuse operations that need confirmation.
Read the [vault security model](docs/design/local-vault.md) before using a
shared machine.

#### Check Windows verification before migrating

```powershell
agentenv vault preflight --json
agentenv vault preflight --verify
```

The first command checks the interactive desktop, local Credential Manager
storage and the verification method without opening the vault or prompting.
The second tests a real confirmation. Neither issues a sudo grant. A
successful probe reports `ready`. A successful challenge reports `verified`.
An unavailable or cancelled check exits with code 4 and gives the reason.

On Windows 11, agentenv prefers Windows Hello. On Windows 10, or when the
desktop interface or a configured Hello device is unavailable, choose
**Verify with Windows sign-in** to use the account running agentenv.
The same choice is available when policy disables the Hello device before
a challenge. Windows sign-in still enforces system policy and must return
the same user identity. Cancellation, a busy device, a timeout or a rejected
challenge stops the operation. No other verifier is tried after a failure.

Windows Hello shows the purpose of the request in the system prompt.
The agentenv window stays hidden, including for commands launched from
an IDE or a background process. Only the Windows sign-in option opens an
**agentenv vault** window. If it opens in the background, select it on
the taskbar.

New confirmations need a connected, unlocked, interactive desktop. Existing
grants remain valid during lock and sleep and end at sign-out or the fixed
24-hour deadline. A service or separate sign-in session cannot inherit one.

Windows checks identity before creating a vault or importing even ordinary
credentials. Backups, exports, restore, key changes and deletion of retained
originals each need their own confirmation. If the system cannot verify the
current account, keep the original provider and resolve the reported issue
before migrating. No separate Windows vault password is needed. A portable
backup still requires its own passphrase.

New ordinary and privileged keys stay on the local machine for that user.
If `vault status --verify` reports an earlier persistence policy, use
`vault rotate-key` and verify the result before retiring the previous keys.
Files from an earlier version remain readable with their original keys.
See the [Windows guide](docs/design/windows-port.md#windows-vault-verification)
for limits and diagnostics.

#### Upgrade a version 1 vault

On macOS, inspect `agentenv keychain status` first. If the installed helper
has a revision below 4, use `agentenv keychain setup --replace-helper` with
the new bundle. macOS may ask you to authorize access to existing items again.

```bash
agentenv vault upgrade --dry-run
agentenv vault upgrade
agentenv vault status --verify
```

Use the configuration that owns the slots. The preview shows assignments
from that configuration without unlocking the file. Version 1 stores all
values under one key and has no domain labels. Normal reads require the
upgrade. If a slot has no binding, check its use and repeat the upgrade
with `--ordinary-slot NAME` or `--privileged-slot NAME` for each such slot.
The upgrade requires a fresh identity check and preserves slot names,
retained originals and the configuration. The previous encrypted file
and its single key still give access to the old mixed vault. See
[Rotate and retire master keys](#rotate-and-retire-master-keys) for retirement.

#### Migrate existing Keychain items

Start with a preview. It reads the configuration without opening a credential
store, creating a vault or writing to disk.

```bash
agentenv vault migrate --all --dry-run
```

Review the selected names and slots. The same command without `--dry-run`
reads each selected Keychain item, creates the vault on first use, verifies
the encrypted copies and switches the definitions together. macOS may ask
for access to each original during this initial copy. Profile references,
usage restrictions, expiration times and fill destinations stay in place.

```bash
agentenv vault migrate --all
agentenv vault status --verify
```

A batch that includes privileged passwords requires a fresh identity check.
It leaves the first-use Touch ID requirement in place. If aliases of the
same original would span both domains, give them distinct original items
before migrating.

You can also pass one or more names, as in `agentenv vault migrate api_token
registry_token`. With `--all`, repeat `--exclude NAME` to skip individual
credentials. `--exclude-auth` skips both sudo and SSH password items. Each
exclusion covers all aliases of the item. Credentials in the same batch
that share an original share one slot. Select them together to keep them
linked. To copy a single value from any supported external provider, use
`agentenv credential migrate NAME --to vault`. Copying a renewable lease
preserves its current expiration but stops renewal.

**Originals are kept by default.** The vault continues to work without
deleting them. Verify the new bindings and make a portable backup before
deciding whether to delete anything. Preview retained originals with
`agentenv vault cleanup --all`. This reads the vault and leaves the originals
untouched. Only `agentenv vault cleanup NAME --yes` or an explicitly confirmed
batch deletes matching originals. Cleanup groups slots by original Keychain
item, including aliases that migrated in separate commands. Excluding any of
them protects the entire original. The preview lists every affected name and
slot. Cleanup checks references in the current configuration only. Check
other configuration files and applications yourself.
If a value changed or access fails, cleanup stops and reports how many items
it finished. Items already deleted stay deleted.

#### Add a credential or recover a vault

```bash
agentenv vault init
agentenv credential add registry_token --provider vault \
    --description "Registry access token." --inject-as REGISTRY_TOKEN
agentenv vault status --verify
```

If the new slot is missing, enter its value with
`agentenv credential set registry_token`. If a value is already present,
check who uses the slot before changing it.

A slot defaults to the credential name. Renaming the definition keeps its
slot. Use `--slot NAME` to choose another slot or explicitly share one. All
configurations using the same data directory share a vault. Even a default
slot can hold a value from another configuration or a removed definition.
Check the slot before using or replacing its value. Use
`agentenv vault status` for the path and public format marker without
unlocking. `--verify` authenticates the file, lists missing or unbound slots
and counts retained originals. It cannot tell whether a remote service
accepts a token.

```bash
agentenv vault backup /secure/location/credentials.aev
```

Choose a new file and a strong, unique passphrase at the hidden prompt.
Every `vault backup` or `vault export` requires a fresh system identity
check, including for an ordinary-only vault and with `--passphrase-stdin`.
On macOS this check can use your account password or biometrics. Both
commands create an encrypted archive. Exporting an individual slot with
`credential migrate NAME --to keychain` also requires fresh confirmation.
None of these operations uses or extends a privileged grant.

Keep the passphrase and a copy of your configuration separately. A portable
backup includes every slot, including unbound ones. Version 2 archives also
record the security domains. Other providers, local keys, the grant and
permission to clean up originals stay out of the backup.

On the destination machine, prepare the platform credential store and restore
the corresponding configuration. On macOS the signed helper must be ready.

```bash
agentenv vault restore /secure/location/credentials.aev
agentenv vault status --verify
```

Restore requires identity confirmation, creates fresh local keys and leaves
the configuration unchanged. A version 1 archive needs the same domain
assignments as a version 1 upgrade. Use `--replace` only when you intend to
replace the current file. It saves the previous encrypted file beside the
new one and keeps the previous keys. Recover lost keys from the original
keychain or use a portable backup with its passphrase. See
[Vault storage and recovery](docs/design/local-vault.md) for paths,
rollback instructions and private pipe input.

#### Rotate and retire master keys

```bash
agentenv vault rotate-key
agentenv vault status --verify
```

After fresh identity confirmation, rotation creates new keys, re-encrypts
the slots, verifies the result and clears the old grant. It leaves the
underlying credentials unchanged. The command prints a path to the
previous encrypted file. Keep it and its keys until you have checked
the new vault and your independent backup.

When you are ready to give up rollback, run
`agentenv vault retire-key PREVIOUS_FILE --yes` with that exact path.
Retirement requires another identity check and permanently removes the
old keys. **All local copies encrypted under those keys become unreadable.**
Portable backups and direct Keychain originals remain usable.

### Credential references, migration and rotation

`credential refs NAME` lists each referencing profile and field, its use,
the effective environment target when applicable, and other definitions that
read the same keychain item or vault slot. `credential list --shared` selects
definitions with such aliases. `--unused` means no profile entry references
the name. Direct fills, session grants and stdin runs still work by name.
Neither filter deletes anything.

`credential rename` changes the name and all recognized references in a
single validated write, including login and sudo entries. Overrides such as
`?as=TOKEN` survive. Update any external scripts that address the old name.

`credential migrate NAME --to keychain` copies the current value and switches
the definition to that item. Service defaults to `agentenv` and account to
the credential name. An occupied destination must already contain the same
value, and another definition cannot own it. The original source is retained.
On macOS, helper revision 3 or later creates the destination without replacing
an existing item. Windows checks for an existing item under the configuration
writer lock. Avoid concurrent writes to the same destination from another
configuration or application during migration. If the config cannot be
published after storage, inspect both locations. A matching copy can be
reused on retry. Migrating a renewable value keeps the issued expiration
and stops automatic refresh for that definition.

`credential rotate` stores a replacement that you obtain from the service.
It does not revoke or reissue a service token. Use the same input modes as
`credential set`. If other definitions share the item, inspect them and
specify `--shared` to replace their common value. Before saving, rotation
checks the new value against the authentication, explicit fill and saved
login requirements of every definition sharing the item. An invalid entry
leaves the stored value and expiration unchanged. Expiration changes apply
only to the named definition after a confirmed save. If this metadata write
fails, the replacement has already been stored.

### Short-lived credentials

Use `--ttl 30m` or `--expires-at 2030-01-02T15:04:05Z` on `add`, `update`
or `rotate`. Durations take a positive integer and one of `s`, `m`, `h` or
`d`. Expiration is stored as an absolute timestamp. Use `--clear-expiry` on
`update` or `rotate` to remove the local cutoff. The CLI checks expiry
before handing out the credential. It cannot revoke values already delivered.

`credential list --expiring` includes expired definitions and those with a
configured cutoff within seven days. Supply another window as needed.
`credential check NAME --min-ttl 30m --json` requires a known remaining
lifetime of at least 30 minutes. Inspect `status` and `reason` even on
failure. For example, `missing`, `locked`, `access-denied`, `expired`,
`too-short` and `unknown` require different remedies. Use the same
`--min-ttl` on `run` to enforce the requirement on the actual values issued.

For a renewable command provider, set `output = "json"` or add
`--output json` to `credential add`. The command obtains a current lease
each time and returns one JSON object with a nonempty UTF-8 string `value`
and an RFC 3339 string `expires_at` on its private stdout. The envelope
is limited to 64 KiB. There is no persistent token cache. The earlier of
the returned expiry and the configured cutoff wins. Shallow commands do
not invoke a provider to discover a dynamic expiration.

## Providers

Choose a provider according to how the credential is managed.

- `vault` uses a [local encrypted file](#encrypted-local-vault). Separate
  platform-store keys protect ordinary and privileged slots. Direct and
  vault-backed items can coexist.
- `keychain` uses the platform credential store: Keychain on macOS, Credential
  Manager on Windows, and a secret-service implementation such as GNOME
  Keyring or KWallet on Linux.
- `command` executes `argv` directly through the operating system, without a
  shell. For ordinary environment injection, its standard output supplies the
  credential, one trailing newline is stripped, and the command inherits stdin
  and stderr. For `sudo` or `ssh-password` use, the provider is confidential
  and noninteractive: stdin and stderr are closed, stdout is bounded, and its
  complete output is validated without stripping a newline. An authentication
  provider must emit only the password bytes, with no CR, LF, or NUL. For
  `credential fill`, the provider is confidential and noninteractive in the
  same way, but one trailing newline is stripped as for environment injection.
  JSON checks, resolved diagnostics, migration, leases and providers selected
  for stdin delivery run without inherited stdin or stderr.
- `env` is useful for CI and already-managed shells. Its value is readable by
  any process that inherits the environment, including an agent process, so it
  is a weaker choice for local use.

For example, a command provider can delegate to an existing password manager:

```toml
[credentials.production_llm]
description = "Production LLM credential."
provider = "command"
argv = ["op", "read", "op://Engineering/Production LLM/token"]
inject_as = "OPENAI_API_KEY"
```

## Running with injected values

Select entries with `--with` and place the target after `--`.

```bash
agentenv run --with llm -- llm-client request
agentenv run --with llm --with kubernetes -- deploy-tool sync
```

Preview a combination without executing a provider or launching the target.

```bash
agentenv run --with llm --with kubernetes --plan --json
agentenv run --pure --keep AWS_REGION --with llm --plan
```

The plan identifies the selected profile and its source, mappings, shallow
credential status, overrides of inherited variables, missing keeps and entries
that contribute no variables. The report omits ordinary and credential values.
A valid plan can still have a missing credential. If the selected profile is
missing, the JSON plan includes the diagnostic and the command exits with
status 3. Injection conflicts return a failed plan with exit status 4. The optional target and its
arguments are never run or echoed by a preview.

To grant a named environment credential to one command without creating an
entry, use `--session NAME`. This uses its default injection name for this
launch only. For a CLI accepting a credential on stdin, use `--stdin-from`.

```bash
agentenv run --pure --session cloud_token --min-ttl 30m -- deploy-tool sync
agentenv run --pure --stdin-from docker_token -- docker login --username alice --password-stdin
```

`--stdin-from` sends the exact issued bytes to a pipe and closes it.
`--stdin-newline` appends one LF. There is no environment mapping for this
input unless you separately select it with `--with` or `--session`. A
credential can have `usages = ["stdin"]` without an `inject_as`. The
`environment` usage also permits stdin and fill for existing workflows.
Use `--pure` if the provider's source variable must stay out of the inherited
environment. Authentication credentials cannot be granted to these consumers.
The wrapper waits for a stdin target and preserves its status. A successful
target with an unconfirmed write returns a credential failure.

Before launching the target, `run` builds and checks the complete injection
plan. It collects credential references and values declared by the entry's
`inject` table. Credential references use `inject_as` or their `?as=` override;
`inject` values are converted from strings, integers, floats, or booleans to
environment strings.

Repeated identical credential-and-target pairs are deduplicated. A credential
used with two different target names is resolved once and injected under both
names. Distinct sources targeting the same environment name are an injection
conflict: `run` reports the conflict with exit code 4, does not resolve a
provider, and does not launch the target. Injected variables override matching
variables inherited from the `agentenv` process; inherited variables by
themselves are never conflicts.

The target receives the original streams except when `--stdin-from` replaces stdin.
`agentenv` does not capture or rewrite them, and the target's exit status
is returned to the caller. A target that cannot be executed returns exit code
`127`.

### Pure runs

`run --pure` launches the target with a curated minimal environment instead
of the full inherited one. The child environment is built in three layers —
a fixed platform base, then explicitly kept variables, then the planned
injections — and contains nothing else. Stray variables in the calling shell,
including exported tokens meant for other tools, never reach the target.

```bash
agentenv run --pure --with llm -- llm-client request
agentenv run --pure --keep AWS_REGION --with llm -- deploy-tool sync
```

The base is a closed list per platform; no name is carried by prefix or
pattern, and names unset in the parent are not synthesized:

- Unix-like systems: `PATH`, `HOME`, `TMPDIR`, `TERM`, `USER`, `LOGNAME`,
  `SHELL`, `LANG`, `TZ`, `XDG_CONFIG_HOME`, `XDG_STATE_HOME`,
  `AGENTENV_FILE`, `AGENTENV_PROFILE`, `AGENTENV_NO_PROJECT`, and the locale
  variables `LC_ALL`, `LC_COLLATE`, `LC_CTYPE`, `LC_MESSAGES`, `LC_MONETARY`,
  `LC_NUMERIC`, `LC_TIME`, `LC_ADDRESS`, `LC_IDENTIFICATION`,
  `LC_MEASUREMENT`, `LC_NAME`, `LC_PAPER`, `LC_TELEPHONE`.
- Windows: `PATH`, `PATHEXT`, `SystemRoot`, `SystemDrive`, `windir`,
  `ComSpec`, `TEMP`, `TMP`, `USERPROFILE`, `HOMEDRIVE`, `HOMEPATH`,
  `APPDATA`, `LOCALAPPDATA`, `ProgramData`, `ProgramFiles`,
  `ProgramFiles(x86)`, `ProgramW6432`, `CommonProgramFiles`,
  `CommonProgramFiles(x86)`, `CommonProgramW6432`, `ALLUSERSPROFILE`,
  `PUBLIC`, `COMPUTERNAME`, `USERNAME`, `USERDOMAIN`, `OS`,
  `NUMBER_OF_PROCESSORS`, `PROCESSOR_ARCHITECTURE`, `AGENTENV_FILE`,
  `AGENTENV_PROFILE`, `AGENTENV_NO_PROJECT`.

The `AGENTENV_*` names and the platform configuration locations are carried
so that a nested `agentenv` call inside a pure target resolves the same
configuration file and profile as the caller.

`--keep <NAME>` carries one additional parent variable and can be repeated.
Names are exact — `[A-Za-z_][A-Za-z0-9_]*`, the same grammar as `inject_as` —
so platform names outside it, such as Windows names containing parentheses,
are covered by the base only. `--keep` without `--pure`, an invalid name, or
an empty name is a usage error (exit `1`) detected before configuration
loading. A kept name that is unset in the parent is reported on standard
error and the run continues without it; the report concerns inheritance only
and appears even when an injection supplies the same name. Injections
override kept and base variables alike.

TLS and proxy configuration — `SSL_CERT_FILE`, `SSL_CERT_DIR`, `HTTP_PROXY`,
`HTTPS_PROXY`, `NO_PROXY`, and their lowercase forms — is deliberately not in
the base, because proxy URLs can embed credentials. On machines that need
them, carry them explicitly:

```bash
agentenv run --pure --keep HTTPS_PROXY --keep NO_PROXY --with llm -- llm-client request
```

Under `--pure`, a non-absolute target is resolved against the child
environment's `PATH`; the platform's additional search locations (such as the
Windows system directories) remain in effect.

### Docker Compose pairing

Keep non-secret defaults, such as ports and image tags, in `.env`. Supply
credentials only through `agentenv run`, then let Compose pass through the
already-injected variable:

```bash
agentenv run --with llm -- docker compose up
```

```yaml
services:
  app:
    image: alpine:3.20
    environment:
      - OPENAI_API_KEY
```

Compose can also use `${OPENAI_API_KEY}` interpolation. Do not put secrets in
an `env_file:`; that pattern copies credentials into a file and is the
anti-pattern this workflow avoids.

## Safety and threat model

`agentenv` itself never prints a resolved credential to standard output or
standard error and writes no log files. Provider-captured candidate bytes are
also excluded from diagnostics, including when a provider exits unsuccessfully
or returns an invalid value. Configuration diagnostics do not echo TOML source
lines or open-schema field values; command-provider diagnostics identify only
`argv[0]`.

This protects against accidental leaks from the CLI. It does not defend
against a malicious local process. The launched `run` target can read the
credentials intentionally placed in its own environment. The target's
standard output and error are external-process output and pass through
unchanged; they are outside the CLI's no-secret invariant. A `command`
provider's inherited standard input and standard error are also owned by that
external command and outside the invariant.

`run --pure` is an environment filter for the launched target, never a
sandbox. The pure target still runs as the same user, in the same working
directory, with inherited standard streams and file descriptors, full
filesystem access — including the user's `agentenv` configuration and the
platform credential store — and unrestricted network access. Credential
resolution is unchanged by `--pure`: a `command` provider's subprocess keeps
the full parent environment.

Both `credential set` and `credential rotate` write the entered value to the
platform credential store. The terminal editor hides input by default. F2 or Ctrl+R deliberately
reveals the entered value in the terminal. Terminal recording or screen capture
can retain that preview, and hiding it again cannot erase those recordings.
The CLI never prints a resolved credential or writes its value to the configuration file.

A caller able to invoke `agentenv` can rewrite injection
topology — point an entry's `credential` reference at a different defined
credential, add a `?as=` override, or edit `inject` tables — without ever
touching a secret value. The mitigations are that every write is
whole-file-validated, secret values never enter the TOML (the sensitive-field
guardrail refuses common plaintext secret fields, and `credential set`, rotation
and migration store credential values in the platform store), all changes
are visible in the file for review, and
`run` still refuses conflicting injection targets. Write-command diagnostics
follow the same no-echo rule as the rest of the CLI: they name paths, never
the user-supplied or stored values.

### Sensitive-field guardrail

Validation checks string fields whose names are exactly `token`, `password`,
`secret`, `api_key`, or `private_key`, or end in one of those suffixes. Such a
field must contain a `credential://` reference. The check covers matching
field names in nested profile data, including tables inside arrays; it does
not inspect every string for secret-like contents. It is a guardrail against
common plaintext credential fields, not a secret scanner. The reserved
`inject` table is excluded because its keys are environment-variable targets.
The closed `fields` table of a saved login describes field selectors, including
`fields.password`. The login's `password` must be a credential reference.

## Exit statuses

Read JSON output on nonzero results for `project status`, `project setup`,
`doctor`, `run --plan`, `credential check` and dialog entry when a report
is available. Earlier argument and configuration failures can leave stdout
empty. A launched program can itself return any of these codes.

| Status | Meaning |
| ---: | --- |
| `0` | Success |
| `1` | Usage or argument error |
| `2` | Configuration-file error, including validation, project-file validation, corrupt project trust state, or Unix permission failure |
| `3` | Unknown profile, entry, field path, or credential name |
| `4` | Credential, expiration, delivery-to-stdin or injection failure |
| `5` | Project trust-state failure: `status` found an untrusted, invalid, or unavailable project file, or `allow`/`revoke` found no project file |
| `6` | Project requirements remain unsatisfied or unchecked during status, setup or diagnostics |
| `7` | `update` could not resolve, download, verify, or install a release, or replaced the binary but could not refresh an agent skill |
| `8` | `credential fill` failed before anything was changed (stderr prefix `credential-fill: <reason>:`) |
| `9` | `sudo` owned execution, protocol, or helper failure (stderr prefix `sudo-execution:`) |
| `10` | `sudo` completion could not be confirmed; the command may have run (stderr prefix `sudo-execution: completion-unconfirmed:`) |
| `11` | `credential fill` failed after the destination may have changed; inspect it before retrying (stderr prefix `credential-fill: <reason>:`) |
| `127` | `run` target could not be executed |

## License

This project is licensed under the [MIT License](LICENSE).
