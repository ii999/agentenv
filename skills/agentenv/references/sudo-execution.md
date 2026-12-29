# Privileged execution with agentenv

Use this reference only for typed `sudo-target` entries. The target binds the
transport, account, credential references, sudo executable, and SSH trust
policy. Do not overwrite an existing non-`sudo-target` entry without asking. If
privileged execution is directly required by the task and no `sudo-target` or
authentication credential is defined yet, confirm any undetermined SSH host
or target parameters first. Create the authentication credential and the
target entry. Default to `keychain` for independent authorization unless the
user has chosen another supported provider. Follow the storage checks below
and execute the command when the credential is available.

## Run, inspect, and check

At task start, inspect the selected target and both authentication stages.
For a vault-backed password, follow
[Prepare privileged access](../SKILL.md#prepare-privileged-access) before
lengthy work. Check the local expiry and request renewal while the user
is available if a later step will outlast the grant. A successful unlock
does not test the password, SSH connection or sudo policy.

```text
agentenv sudo --with local_admin -- /usr/bin/id -u
agentenv --profile work sudo --with prod_admin -- /usr/bin/systemctl restart nginx
agentenv sudo --with prod_admin --cwd /var/lib/example -- /usr/bin/tee config.json
agentenv sudo --with prod_admin --plan --json -- /usr/bin/systemctl restart nginx
agentenv sudo --with prod_admin --check --json
```

The executable and optional cwd are absolute destination paths. Everything
after `--` is one argv, without implicit shell interpolation. `--plan` does not
resolve a credential, evaluate SSH config, or connect. `--check` checks the
helper and transport prerequisites and does not test sudo authentication.

Never request or place a password in chat, argv, environment variables,
configuration values, command stdin, or a generated file. Do not use `sudo -S`,
`sshpass`, Expect, or a PTY as a fallback. Execution is pipe-based and does not
support interactive programs, `requiretty`, password changes, MFA, or arbitrary
PAM conversations. Local execution refuses a terminal as stdin, so run it with
stdin redirected from a file, a pipe, or `/dev/null` when the tool harness
provides a terminal.

## Define authentication credentials

```text
agentenv credential add prod_account --description "Production deploy password." --provider keychain --service agentenv.sudo --account prod/deploy --usage sudo --usage ssh-password
agentenv credential set prod_account --input dialog --json
agentenv credential update prod_account --usage sudo --usage ssh-password
```

When the user chooses `vault`, keep the authentication-only usages and use
`--provider vault` without `--service` or `--account`. All such slots use the
privileged domain. Without an active grant, first use requires Touch ID on
macOS or Windows verification on an interactive desktop. Windows sign-in can verify the
same account when Hello is unavailable. The user completes the system
prompt directly. Tell the user that confirmation covers
all privileged slots for 24 hours, including lock and sleep. A diagnostic
check cannot start a grant. Respect cancellations and report verification
failures. Follow [Local vault](../SKILL.md#local-vault) to
check for an existing value before opening the editor. A missing file or
master key calls for recovery.

For a missing keychain item or a confirmed missing slot in a verified vault,
tell the user you are opening the local credential window. Launch
`agentenv credential set <name> --input dialog --json` without a PTY,
wait for `status: "stored"`, and then continue the task without stopping first
to ask whether to open the window. On a remote or headless host without a
graphical session, explain that limitation and ask the user to run
`agentenv credential set <name> --input terminal` in their own terminal.
`credential update` changes purpose metadata only; it does not resolve, copy,
or replace the stored value. Authentication definitions cannot use the env
provider, `inject_as`, or a reference with `?as=`.

An authentication-purpose command provider must be noninteractive. agentenv
closes its stdin and stderr, bounds stdout, and validates the complete output
without removing a trailing newline. Configure it to emit only the complete
password bytes, with no CR, LF, or NUL. This differs from ordinary environment
injection, where command providers inherit stdin/stderr and strip one trailing
newline.

SSH login and sudo are separate authentication stages. Prefer separate stored
values. One definition may be shared only when it explicitly permits both
`ssh-password` and `sudo`; each stage still validates and delivers it once.
Rotating a shared definition changes both uses.

Each delivered value must be nonempty, complete UTF-8 of at most 255 encoded
bytes, and contain no CR, LF, or NUL. Preserve every other byte represented by
the UTF-8 value, including leading and trailing spaces. Never trim, truncate,
retry, or substitute a different credential.

## Configure and operate SSH targets

SSH-config mode selects an existing alias. Explicit mode supplies hostname,
user, and numeric port and reads no SSH config. Both require a verified
known-hosts file, a stable host-key alias, an absolute remote helper path, and
an explicit public-key or password method. Verify host fingerprints through a
trusted channel; `ssh-keyscan` alone is not identity verification.

An unprivileged `agentenv-sudo-helper` that speaks the client's helper protocol
must exist at the configured remote path. Any release's helper of the same
protocol works, so an ordinary `agentenv update` keeps deployed helpers usable;
only a protocol change forces redeployment. Deployment is a separate
user-authorized operation:

```bash
agentenv sudo --with <entry> --deploy-helper [--from <file>] [--force] --json
```

Run it only when the user asks to set up or upgrade a target's helper. It uses
the target's own SSH route and login method, installs or upgrades the helper at
`helper_path`, and finishes with the check handshake; `up-to-date` means
nothing changed. When execution or `--check` fails with
`helper-identity-mismatch` or `helper-handshake-missing`, report the
remediation command the error names and stop; never run it as automatic
remediation, and never install, upload, update, or replace the remote helper
by any other means. `ssh-connect-failed` is a connection or login problem, not
a helper problem, and names no remediation. A stderr line starting with
`sudo-helper: update-available:` means the handshake found a compatible helper
that is older than the one this agentenv ships, and the session continued with
it. Judge the command or check by its own exit status as usual, and relay the
suggested command to the user rather than running it (`--check --json` reports
it as `helper_update`). After `agentenv update`, a non-empty
`helper_redeployments` list names the targets whose helpers the installed
release cannot use (a helper protocol change, or a downgrade to 0.6.0 or
earlier); relay it to the user rather than running it. An incompatible helper fails
closed without releasing the sudo password. Exit `9` with
`helper-deploy-<reason>` leaves the previous helper,
the newly verified one, or nothing at the path, so rerunning is safe once the
reason is addressed.

Sudoers must grant the actual requested executable and arguments. Do not
broaden policy, add NOPASSWD, or substitute a privileged shell or wrapper.

## Interpret completion

Return target exit codes unchanged. Code `9` identifies an owned execution,
protocol, or helper failure. Code `10` means agentenv could not confirm how the
command ended, locally or over SSH: a lost connection, sudo not exiting after a
forwarded cancellation signal, or incomplete output. The command may have run;
never retry a code-10 operation automatically. Owned failures carry a
`sudo-execution:` stderr prefix, which distinguishes them from a target that
itself exits with `9` or `10`. A cancelled run reports the observed status. A
valid remote result containing status `255` is still an observed target status,
and a later `sudo-execution:` warning does not replace a reported status.

Real compatibility evidence is incomplete. Linux destinations were measured
only on arm64 Debian 13 with sudo 1.9.16p2, where the repository labs cover local
sudo, SSH key, agent, and password stages, streams, statuses, cancellation,
disconnects, sudoers policy variations, and refusal cases. The native macOS
OpenSSH client passed its lab against that destination. macOS local sudo
remains unverified.
Windows SSH execution uses the native Win32 OpenSSH client with a private
named-pipe resolver and a one-shot askpass broker, and talks to the same Unix
remote helper. MSYS/Cygwin clients, Windows ProxyJump and native Windows
local sudo/UAC remain unsupported.
