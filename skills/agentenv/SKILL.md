---
name: agentenv
description: >-
  Read and edit the user's local environment configuration and run commands
  with injected credentials through the agentenv CLI. Use when a task needs
  user-specific configuration such as LLM endpoints, models, kubernetes
  contexts, or CI settings; when a command requires an API key or other
  secret; when the user asks to save configuration or register a credential;
  when a configured local or SSH sudo target must run a privileged command;
  when a login form or API-key field in a browser or a native macOS
  application you are automating (including through computer use) needs a
  stored credential; or when project instructions mention agentenv.
  Credentials are delivered through bounded consumer-specific channels and
  are never printed.
---

# agentenv

`agentenv` reads a local TOML configuration file that holds ordinary values
and references to credentials. Credential values live in an environment
variable, the platform credential store, or an external command — never in
the file. The CLI reads values, edits the file with validated
format-preserving writes, and launches target processes with selected
values injected into a temporary environment.

Confirm the CLI is available with `command -v agentenv` before relying on
it. If it is missing, say so and stop; do not reconstruct its behavior by
reading the config file directly.

## Hard rules

- Never print, log, persist, or summarize a resolved credential value. Do
  not launch `agentenv run` with a target chosen to reveal its own
  environment — `env`, `printenv`, `set`, `sh -c 'echo $VAR'`, or writing
  the environment to a file are all violations.
- Never write a secret value into the config file. `set` is for ordinary
  values; `credential add` writes a definition only; `credential set`, `rotate`, and
  migration to keychain store values in the platform credential store.
- Do not guess an unrelated field name, silently switch profiles, or
  substitute another credential when expected configuration is absent, and
  never leave a required step unexecuted only to report at the end of the task
  that a credential or entry was missing.
- When a credential (and its entry reference) is directly required by the
  current task and not yet defined in the configuration, create the `keychain`
  credential definition (`agentenv credential add ...`) and entry reference
  (`agentenv set ...`, initializing the config file with `agentenv init` if
  needed) right away, tell the user you are opening the credential window, run
  `agentenv credential set <name> --input dialog --json`, wait for
  `status: "stored"`, and immediately execute the dependent step.
- When an existing `keychain` credential has no stored value yet, do not end
  the turn or ask permission before opening the input window. Tell the user you
  are opening the credential window, run
  `agentenv credential set <name> --input dialog --json` right away, wait for
  its completion, and continue the task once it reports `status: "stored"`.
- When other required configuration (such as a profile, ordinary entry, or
  non-secret field whose value is not already determined by the task) is
  missing, ask the user right away for confirmation and any needed values,
  create it with `agentenv set` (or `agentenv init`), and continue the task.
- Read the config through the CLI, not by opening the TOML file, so
  profile selection, credential indirection, and validation apply.
- After `credential fill` writes a value into a browser field or desktop
  application, do not read that field back, evaluate its value, or take a
  screenshot that shows it. The fill result is the only thing you may report.

## Reading configuration

Work top-down; skip steps you have already done in this session.

1. `agentenv project status --json` — discover the nearest project file and
   its trust state before reading profile-dependent configuration. Its report
   is written to stdout even when it exits `5` or `6`; an exit `2` leaves
   stdout empty.
2. `agentenv list --json` — discover profiles and entries.
   `agentenv list --profiles` lists profile names without selecting one.
3. `agentenv show <entry> --json` — inspect an unfamiliar entry before
   using it. Credential fields appear as a `reference` member
   (`credential://<name>` or `credential://<name>?as=<ENV>`), never as a
   value.
4. `agentenv get <path>` — read one ordinary scalar. Use `--json` for an
   array or table. Reading a credential field returns the reference
   string, not the secret.
5. `agentenv find <needle> --json` — search entry names, field names,
   descriptions, and string values when you do not know where something
   lives. Add `--all-profiles` to search every profile.
6. When a tool documents environment names, use `agentenv find --provides OPENAI_API_KEY --provides OPENAI_BASE_URL --json` to find entries that supply all of them. Review a match before selecting it.

Paths are dot-separated field segments within the selected profile, for
example `llm.model`. Quote a segment containing punctuation or spaces:
`servers."my host".port`. The profile is not part of the path; select it
with `--profile <NAME>` (precedence: `--profile`, then `AGENTENV_PROFILE`,
then the trusted project-file pin, then `default_profile` in the file). This
applies to reads, `run`, `set`, and `unset`. `--create-profile` requires an
explicit `--profile` and never uses the pin.

## Project-scoped configuration

`agentenv` discovers the nearest regular `.agentenv.toml` while walking from
the working directory toward the filesystem root. The file has a closed,
selection-only schema: `version = 1`, an optional non-empty `profile`, and
optional `[requires.<entry>]` tables with a non-empty `reason` and optional
entry-relative `fields` that, when present, are non-empty. It is limited to
64 KiB and cannot contain
values, credential definitions, `inject` tables, or `credential://` strings.

Project files are inert until their exact contents are approved. Use
`agentenv project status`, `agentenv project allow`, and `agentenv project
revoke` to inspect, approve, and remove approval. Approval is kept in the user
state directory, outside the repository; editing the file makes it untrusted
again. An untrusted file affects no ordinary command except for one stderr
notice.

Use `--no-project`, or a non-empty `AGENTENV_NO_PROJECT`, to bypass discovery
for a command outside the `project` group. The bypass never applies to
`project status`, `project setup`, `project allow`, or `project revoke`, which always discover
the nearest file.

`project status --json` deliberately writes its report to stdout with exit
status `5` for an unavailable, invalid, or untrusted project state and with
exit status `6` when requirements are unsatisfied or cannot be checked. Exit `2`
covers configuration errors, including project-file validation errors, and
leaves stdout empty for this command.

Use `agentenv doctor --with ENTRY --json` to check a run selection, or
`doctor --project --json` for declared requirements. These are shallow
checks. Add `--resolve` only for providers the task needs. This can execute
commands and request access to the platform store. Read the report even when
a diagnostic exits nonzero.

When setting up a project, `project init --profile work --require llm.model`
creates a selection-only file without granting approval. Review it before
approval. For a trusted project, `project setup --json` reports missing
fields and local candidates. Never silently copy a different profile.
After confirming the source or missing ordinary values, use
`--from ENTRY=PROFILE.ENTRY`, `--set PATH=VALUE`, `--set-json PATH=JSON`, or
`--bind PATH=NAME`. The last option references an existing credential by name.
Setup fills gaps only. Read `applied` and recheck any remaining requirements
on exit 6 before attempting another write.

## Running a command that needs credentials

Use `run` with one or more `--with <entry>` flags and the target after
`--`:

```bash
agentenv run --with llm -- llm-client request
agentenv run --with llm --with kubernetes -- deploy-tool sync
```

Each `--with` entry contributes its credential references and its `inject`
table (which maps environment names to ordinary fields of that entry). A
credential injects under its `inject_as` name unless the reference carries
a `?as=<ENV>` override. Use `agentenv run --with ENTRY --plan --json`
before an unfamiliar launch. Check the selected profile, actual targets,
overrides, conflicts, and warnings. A valid plan does not establish that the
credentials are available. It never resolves a provider or runs a target.

Use `run --pure --session NAME -- PROGRAM` for one launch using an existing
environment credential without editing an entry. For a command documented to
accept a password on stdin, use `run --pure --stdin-from NAME -- PROGRAM`.
This closes the pipe after the issued bytes. Add `--stdin-newline` only for
a consumer that needs a trailing LF. Use `--min-ttl 30m` on `run` if a task
requires known remaining validity.

Except for explicit stdin delivery, the target's streams pass through unchanged and its exit
status is returned. Conflicting injections (two sources targeting one
environment name) abort with exit code 4 before anything resolves or
launches.

Add `--pure` to launch the target with a curated minimal environment: a
fixed platform base (PATH, HOME, locale, `AGENTENV_*`, and similar
process-critical names), plus variables carried explicitly with repeatable
`--keep <NAME>`, plus the injections — nothing else from the calling shell.
A kept name unset in the parent is reported on stderr and the run
continues. `--pure` filters the target's environment only; it is not a
sandbox, and nested `agentenv` calls inside the target still resolve the
same configuration. Credential resolution is unchanged by `--pure`: a
`command` provider's subprocess keeps the full parent environment.

## Writing configuration

Use these when the user asks to record configuration, when creating an entry
or credential reference directly required by the current task, or after
confirming missing configuration with the user:

```bash
agentenv init                            # create the config file; refuses to overwrite
agentenv set <path> <value>              # write one value; creates intermediate tables
agentenv set <path> <value> --type int|float|bool|json
agentenv set llm.model gpt-5 --description "Default LLM."   # creates the entry too
agentenv set <path> <value> --profile dev --create-profile "Dev profile."
agentenv unset <path>                    # remove one field or table
```

Every entry needs a description; creating a new top-level entry requires
`--description` on the same `set`. An unknown profile is an error unless
you pass `--create-profile` with an explicit `--profile`. Every write is
whole-file validated first and refused if the result would be invalid, so
a rejected write leaves the file byte-identical — report the diagnostic
rather than retrying variations blindly.

Validation refuses plaintext values in string fields named (or suffixed)
`token`, `password`, `secret`, `api_key`, or `private_key`: such fields
must hold a `credential://` reference. When the user hands you a secret to
save, define and store it as a credential instead (next section), then
reference it.

## Managing credentials

```bash
agentenv credential list --json          # definitions + shallow status; resolves nothing
agentenv credential check <name> --json  # resolve one credential and read status or failure reason
agentenv credential refs <name> --json   # profile references and shared keychain definitions
agentenv credential list --expiring 7d --json
agentenv credential check <name> --min-ttl 30m --json
agentenv credential add <name> --description "<text>" --provider env \
    --env-var <NAME> --inject-as <ENV>
agentenv credential add <name> --description "<text>" --provider keychain \
    --service <service> --account <account> --inject-as <ENV>
agentenv credential add <name> --description "<text>" --provider command \
    --argv <arg> [--argv <arg> ...] --inject-as <ENV>
agentenv credential set <name> --input dialog --json  # open local entry; wait for its result
agentenv credential remove <name>        # remove an unreferenced definition; keeps the stored value
agentenv credential remove <name> --delete-stored --yes  # also delete the keychain value (irreversible)
```

Check `credential refs` before changes. `credential list --unused` means no
profile references were found. A credential can still be used directly.
For a requested rename, `credential rename OLD NEW` also updates recognized
references. `credential migrate NAME --to keychain` retains the original
source and copies the currently issued value. On macOS, migration requires
credential helper revision 3 or later. Check `agentenv keychain status --json`
and obtain permission before replacing an installed helper, as macOS may
request authorization for existing items again. `credential rotate NAME --input
dialog --json` stores a replacement supplied by the user. It cannot renew
a remote service token. Do not use `--shared` without authorization to change
the shared item. Follow the same local input rules as for `credential set`.

Use `--usage fill` for a login-only password or `--usage stdin` for stdin-only
delivery. Neither needs `--inject-as`. Use `--allow-origin`, `--allow-bundle-id`
or `--allow-executable` for agreed destinations. Updating any of these replaces
the complete destination list. Never widen an existing policy to work around
a denied target. A configured cutoff (`--ttl` or `--expires-at`) can further
limit a command provider that returns a fresh JSON lease (`--output json`).
On expiry, obtain renewal from the intended source. Never extend a cutoff
or remove restrictions without authorization.

Remove a definition only when the user asks. `credential remove` refuses
while entries reference the credential and lists those paths; remove the
references only if the user wants them gone too. `--delete-stored` permanently
deletes the keychain value: pass `--yes` only after the user explicitly
confirms deleting that stored value in this conversation. On macOS an older
credential helper refuses deletion and points to
`agentenv keychain setup --replace-helper`; that replacement can make macOS ask
to authorize existing items again, so ask the user before running it.

Order for a new credential: `credential add` the definition, store the value
with `credential set` for the `keychain` provider, and reference it from an
entry field as `credential://<name>` (creating the config file with `init` if
needed). Env and command credentials get their values from their external
systems; `credential set` does not apply to them.

When a credential is directly required to complete the current task and is not
yet defined in `agentenv`, create its `keychain` definition and entry reference
directly, then immediately open the input dialog rather than skipping the work
and reporting a missing credential at the end. Whenever a `keychain` credential
needed by the task has no stored value — whether you just created its
definition or an existing definition failed `credential check`, `run`, `sudo`,
or `credential fill` because the item is missing from the keychain — open the
dialog immediately in the same turn without pausing to ask whether to open it.
Tell the user to enter the value in the local window and save, launch
`credential set <name> --input dialog --json` without a PTY, and keep the
command running until it completes, including across tool session yields; an
open window is not a completed save. Never inspect, capture, read, or automate
the live entry window or clipboard. The user enters and checks the value there,
and the command returns only completion metadata.

Continue the dependent task only after exit 0 and JSON `status: "stored"`.
`status: "cancelled"` means entry ended without a confirmed save; report it
and leave the dependent action stopped. `status: "failed"` includes a
nonsecret `reason`; report the diagnostic. `store-unconfirmed` means a write
may have occurred, so do not claim the previous value is unchanged or retry
automatically. Startup/configuration errors can exit before JSON is emitted;
handle a nonzero exit or missing result as failure. A save already in progress
finishes before the command returns; a confirmed write reports `stored` even
if the user requested closure during that write.

The dialog needs a graphical session on the machine running agentenv. On a
remote or headless host, explain that limitation and have the user run
`agentenv credential set <name> --input terminal` themselves in that host's
terminal, then confirm completion. Do not substitute an Agent-owned PTY or
stdin pipe. Never ask for the value in chat or place it in argv, an environment
variable, a command pipe, or a file. Terminal input supports a local reveal
toggle, so its screen output must remain outside the Agent's tools.

Prefer `keychain` or `command` providers for local use; `env` exposes the
value to every process inheriting the environment and suits CI.

### macOS Keychain diagnostics

macOS credential access uses an installed `agentenv-keychain-helper` whose
signed file is preserved across ordinary CLI updates. Existing credentials
may need an initial authorization for this helper.

Use `agentenv keychain status --json` to inspect lock state, session interaction,
and helper installation without reading credentials. Locked Keychains open a
system-owned unlock window during credential access when the session supports
it; tell the user to complete that window and wait for the command's result.
The operation resumes after successful unlock. `agentenv keychain unlock`
also requests that system window explicitly. Do not obtain the login password
through chat, argv, environment variables, or a file.

An unlocked Keychain can still deny an item's access. Relay the classified
failure and OSStatus; do not repeatedly unlock it or claim a missing credential
when authorization failed. Missing or invalid helpers cause an explicit error;
credential operations do not install or replace them. `agentenv keychain setup`
prepares the dedicated helper from a complete installed bundle. If its source
executable is absent, report that the complete bundle must be installed or built.
Perform setup or repair only within the task's authorized scope.
`setup --replace-helper` intentionally changes the
Keychain client and may require authorization again; use it for an intended
helper upgrade or repair, not as a retry for transient read failures.

A lost save response reports that the value may have been stored. Do not retry
automatically. System unlock and item authorization share the enclosing
command's timeout; increase `credential fill --timeout-ms` when a user needs
time to complete the window.

## Docker Compose pairing

Keep non-secret settings in `.env`. Inject credentials only for the process
that needs them, then let Compose receive the injected variable:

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

`${OPENAI_API_KEY}` interpolation is also supported by Compose. Do not use an
`env_file:` containing secrets; it persists credentials in a file.

## Saved logins and shared browser sessions

When a matching `kind = "login"` entry exists, verify the intended destination
using the existing browser or desktop tool. Use `credential fill --with ENTRY`
with the appropriate backend. The login supplies the URL or application
identity and field names. A two-field replacement reports `fields-filled`.
Exit 11 can mean that only the username was changed. Do not submit or retry
when delivery is uncertain.

If the browser host supplies a shared Playwright `browser.bind()` endpoint,
check `credential fill --capabilities --json` and use `--backend playwright
--browser chromium|firefox|webkit --endpoint URL` with the correct family.
The CLI needs Node.js 24+ and a matching trusted `playwright-core` package
from the user config directory or `AGENTENV_PLAYWRIGHT_CORE`. Use the
same page and field selection rules as CDP. Never substitute a new browser
or a package from an untrusted checkout. Turn off recording before filling.

## Filling a credential into a browser field

Use `credential fill` when a page you are driving needs a stored credential
in one input field. It writes the value through the browser's debugging
protocol; you keep navigating and submitting with your own browser tool.

```bash
agentenv credential fill --capabilities --json
agentenv credential fill <name> --backend cdp --endpoint http://127.0.0.1:<port> \
    --page-url <exact page URL> --selector '<css of the one input>' --json
```

Steps:

1. Confirm `--capabilities` lists the `cdp` backend as available. Your
   browser must expose a loopback Chrome DevTools Protocol endpoint (a
   Chromium started with `--remote-debugging-port` and a non-default
   `--user-data-dir`, or the endpoint your browser tool already uses). If
   there is none, say so; do not launch a browser or paste the value.
2. Navigate to the page with your browser tool, then pass the page's exact
   URL and a CSS selector that matches only the target input. Add
   `--page-match origin-path` when the URL carries volatile query
   parameters, `--frame-selector` for each iframe on the way to the field,
   and `--context-index` if the same URL is open in several contexts.
3. Close DevTools on that tab and keep tracing, screencasts, HAR, and video
   recording off while filling; agentenv fails only on the open DevTools
   window because the other recorders cannot be detected.
4. Run the command. Success prints only
   `{"version":1,"backend":"cdp","effect":"field-filled"}`; the field's
   previous content was replaced and the page received normal input events.
   Continue with your own tool to submit.

Credentials must permit `fill` or `environment` usage. The value
must be a single line of at most 8,192 bytes without control, line-separator,
or bidirectional-control characters (`value-unsupported` otherwise). A
command provider runs without a terminal and its one trailing newline is
stripped; empty, NUL, or non-UTF-8 provider output is a credential error
(exit 4). The whole operation, including a keychain authorization dialog on
first access, runs under `--timeout-ms` (default 30,000); raise it when the
user must click through such a dialog. `credential fill` does not verify the
field, submit the form, or log in; report the effect, not a success you did
not observe.

Failure reasons on stderr (`credential-fill: <reason>: <message>`). Exit 8,
nothing changed: `backend-unavailable`, `permission`, `connect-failed`,
`version-unsupported`, `recording-conflict`, `context-absent`, `page-absent`,
`page-ambiguous`, `frame-absent`, `frame-ambiguous`, `frame-invalid`,
`target-absent`, `target-ambiguous`, `target-hidden`, `target-disabled`,
`target-readonly`, `target-unfillable`, `target-changed`,
`value-unsupported`, `timeout`, `cancelled`. Exit 11, the field may hold the
value: `timeout`, `cancelled`, or `delivery-failed` after the value was sent,
and `cleanup-unconfirmed` after a delivered value.

## Filling a credential into a macOS application

Use `--backend desktop` when a native macOS application you are driving
with computer use needs a stored credential in one text field. agentenv
finds the field itself through the Accessibility API; the application can
stay in the background.

```bash
agentenv credential fill --capabilities --json
agentenv credential fill <name> --backend desktop --expect-bundle-id <bundle id> \
    --element-role <text-field|secure-text-field|text-area> \
    --element-label '<label>' --json
```

Steps:

1. If `--capabilities` reports `desktop` as unavailable, read its detail.
   If the screen is locked, ask the user to unlock the session locally.
   When it names a sandbox, your shell runs in a command sandbox (as Codex's
   does by default): run every agentenv desktop command with your host's
   escalated permission, and check `--capabilities` again that way. Otherwise
   tell the user that agentenv needs Accessibility permission, run
   `agentenv credential fill --setup`, and ask them to enable `agentenv`
   under System Settings > Privacy & Security > Accessibility. Continue once
   `--setup` exits 0. Never change System Settings yourself.
2. Take a screenshot or accessibility snapshot of the window with your
   computer-use tool and read the target field's role and label from it (for
   example `AXTextField/AXSecureTextField "Password"` gives
   `--element-role secure-text-field --element-label Password`). Use the
   application's bundle identifier; pass `--expect-pid` only when several
   instances run, and `--window-title` when several windows hold matching
   fields.
3. Do not click or type into the field first. Background computer use may not
   move the application's keyboard focus, and Claude's computer use refuses
   password fields; agentenv addresses the element directly.
4. Run the command. Success prints
   `{"version":1,"backend":"desktop","effect":"field-filled"}`; the previous
   content was replaced. Then continue with your computer-use tool to submit,
   without first taking a screenshot of a plaintext field that now shows the
   value.
5. Use `--input keys` only when the application ignores the filled value
   (for example it does not enable its submit button). It reports
   `input-sent`, and fields that hide their length, such as macOS secure
   fields, refuse it with `target-unfillable`.

`target-absent` and `target-ambiguous` mean the label, role, window title, or
bundle identifier did not select exactly one text input: re-read them from a
fresh snapshot. `permission` means the Accessibility grant is missing or was
revoked, or, when the message names a sandbox, that your shell runs in a
command sandbox (as Codex does by default). In that case rerun the same
command with your host's escalated permission (in Codex, request escalation
for the command); do not try to leave the sandbox any other way. The value limits, exit codes, and failure reasons are those listed
for browser filling.

## Privileged execution

When the request uses a configured `sudo-target`, read
[references/sudo-execution.md](references/sudo-execution.md) before planning,
checking, executing, creating, or rotating that target. It contains the exact
local/SSH commands, authentication-purpose workflow, one-shot failure rules,
and current platform limitations. Ordinary `run --with` must not consume an
authentication credential.

## Exit codes and errors

| Code | Meaning | Typical response |
| ---: | --- | --- |
| 0 | Success | — |
| 1 | Usage or argument error | Fix the invocation |
| 2 | Config-file error, including project-file validation, corrupt trust state, or Unix permission bits not ⊆ 0600 | Run `agentenv validate`; report the diagnostic |
| 3 | Unknown profile, entry, field path, or credential definition | Re-check with `list`/`find`; if it is a credential (and entry) directly required by the task, create it with `credential add` / `set` and open `credential set <name> --input dialog --json`, otherwise ask the user for confirmation and create the missing configuration before continuing |
| 4 | Credential resolution failure or injection conflict | If a `keychain` credential has no stored value, tell the user you are opening the credential window, run `credential set <name> --input dialog --json`, and continue once stored; otherwise run `credential check <name>` and report without substituting |
| 5 | Project trust-state failure | Run `agentenv project status`; use `allow` or `revoke` as indicated |
| 6 | Project requirements unsatisfied or unchecked during status, setup or diagnostics | Read the status report and repair the reported requirement or profile selection |
| 7 | `update` failed, or replaced the binary but left an agent skill unrefreshed | Relay the diagnostic; rerun `agentenv update --force` once the cause is fixed |
| 8 | `credential fill` failed before anything was changed (`credential-fill: <reason>:`) | Fix what the reason names: the endpoint, page URL, frame chain, selector, an open DevTools window, the desktop application, element label, role, or window title, the Accessibility permission, or the credential's value; a `cancelled` or `timeout` reason may simply be retried |
| 9 | Owned sudo execution, protocol, or helper failure | Relay the diagnostic; repair the named prerequisite before retrying |
| 10 | Sudo completion could not be confirmed, locally or over SSH | Do not retry; report that the command may have run |
| 11 | `credential fill` failed after the field may have changed | Do not retry automatically; tell the user the field may hold a partial or complete value and let them inspect it |
| 127 | `run` target could not be executed | The target command is missing, not agentenv |

Diagnostics never echo secret values, so it is safe to relay them to the
user verbatim.

### Windows desktop credential filling

Use `credential fill NAME --backend desktop --expect-pid PID` only after your
desktop automation has focused an empty intended input in that process. Do
not steal focus while filling. Windows requires a writable UI Automation Edit
control and no held modifier keys. It inserts text without clearing or
submitting; `input-sent` does not establish login success. Never read back a
credential to verify it. Capabilities reports desktop runtime availability
as unknown until the actual target is checked. Exit 11 is uncertain mutation:
never retry automatically. Prefer CDP when the browser exposes a supported
loopback debugging endpoint. Windows `keychain` and `command` credentials use
the confidential resolver; no environment-value workaround is needed.
