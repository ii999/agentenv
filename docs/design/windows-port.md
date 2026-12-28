# Windows credentials, sudo client and credential filling

The Windows client supports direct credentials and an optional encrypted
vault. Remote sudo uses the matching Unix helper. Local UAC elevation and
a Windows sudo server are outside the scope of this client. Keep `agentenv.exe` and the matching
`agentenv-ssh-askpass.exe` companion in the same installed bundle.

## Boundaries

* SSH: native `OpenSSH_for_Windows` only; direct public-key/agent and saved
  password authentication retain strict pinned host verification, `ssh -G`
  policy validation, independent login/sudo lookups and no implicit retries.
  MSYS/Cygwin `ssh`, custom ProxyCommand and Windows ProxyJump are rejected.
  Ctrl+C and Ctrl+Break become protocol cancellation; observed remote results
  retain their status and unconfirmed completion remains exit 10.
* Credential resolution: one local named pipe with a protected current-user
  DACL, remote clients rejected, first-instance-only creation, and OS peer-PID
  verification. Child clients use anonymous security QoS to prevent pipe-server
  impersonation. There are no secret temporary files, argv values, environment
  values or resolver stdout. The job is assigned before any provider request,
  so dropping the operation kills the resolver and provider descendants.
* SSH askpass: additionally binds the actual helper image, its parent SSH PID,
  exact expected prompt and invocation marker. A single connected instance
  permits one response. The helper writes only to SSH's dedicated askpass
  stdout. Explicit response-consumption acknowledgements precede pipe closure.
* Filling: CDP keeps its existing targeting and mutation semantics. Windows
  desktop filling validates foreground PID, focus identity and a writable UIA
  Edit control. For saved logins, a dedicated MTA worker checks the password
  field name or automation ID and its password flag, then sets the optional
  ordinary username through the Value pattern. The client disables
  [automatic focus changes](https://learn.microsoft.com/en-us/windows/win32/api/uiautomationclient/nf-uiautomationclient-iuiautomation2-put_autosetfocus)
  for this write and verifies the focused password field again afterwards.
  The worker never receives the password.
  A saved executable and configured allowlist are checked against the canonical
  path of the running process with its process handle retained. After
  revalidation, the operation performs a single Unicode
  `SendInput` batch itself; no detached worker can type after cancellation.
  Buffers holding UTF-16 input events are zeroized on drop.

The threat boundary remains normal-workflow confidentiality, not protection
against deliberate reads by the same user, an administrator or the destination.
A compromised trusted executable or provider is outside it. Pipe routing names
and process identifiers are not advertised as secret bearer credentials.

## Windows vault verification

Vault storage lives in `%LOCALAPPDATA%\agentenv\vault`. The configuration
uses `%APPDATA%\agentenv\config.toml` by default. A roaming configuration
can therefore reference a vault that is absent on another computer.
Use a portable backup to move the values and review the destination's
configuration independently.

### Readiness and first use

```powershell
agentenv vault preflight --json
agentenv vault preflight --verify --json
agentenv vault status --verify --json
```

The first command checks the Windows build, current session, access to
the input desktop, the ability to persist generic credentials locally
and the available identity mechanism. It never reads a vault, enumerates
credentials, opens a confirmation dialog or creates a grant. The JSON
fields `interactive_desktop`, `local_key_storage`, `hello` and `method`
describe the result. Status `ready` means the prerequisites are present.
Only a successful `--verify` challenge reports `verified`. An unavailable
or declined challenge reports a reason and exits with code 4. The final
command checks the actual vault, its bindings and remaining grant time.

The CLI and detached resolver create their own top-level window on a dedicated
thread. For Windows Hello this window has no controls and stays hidden.
The thread passes its handle and the operation description to the system
verifier immediately and pumps messages until completion or cancellation.
Only the Windows sign-in route shows an application window and waits for
the user to choose **Verify with Windows sign-in** while it is in front.
The resolver retains its private named pipe and kill-on-close job and runs
without a console.
A verification request has a 285-second limit. At expiry, the command
releases its locks and discards any late response. If the system sign-in
window is still visible, dismiss it before starting a new request.
A [pseudoconsole handle](https://learn.microsoft.com/en-us/windows/console/getconsolewindow)
can refer to an invisible window and cannot establish desktop access.

| Condition at preflight | Action |
| --- | --- |
| Windows build 22000 or later with Hello available | Request Windows Hello for the named operation. |
| Windows 10, missing desktop interop, absent device, no enrollment or a Hello device disabled by policy | Explain the reason and offer **Verify with Windows sign-in**. The operating system must allow the selected sign-in method. |
| Busy device, unexpected verifier error or timeout | Stop and report the condition. Never retry through a different method. |
| No interactive desktop or disconnected session | Resume an unlocked interactive session and run the command again. |
| No durable local credential store | Resolve the Windows session or Credential Manager policy problem before migrating. |

Microsoft documents [desktop Hello interop](https://learn.microsoft.com/en-us/windows/win32/api/userconsentverifierinterop/nf-userconsentverifierinterop-iuserconsentverifierinterop-requestverificationforwindowasync)
from build 22000. The method is selected before the challenge. A cancelled
or rejected challenge, including a policy denial during verification, is
final. A fresh grant is shared across privileged slots for 24 elapsed hours
in the same Windows logon and session. Locking and sleeping preserve that
deadline. Signing out ends the grant. Reuse does not open a window.

### Windows sign-in

The user explicitly chooses the system-account route in the agentenv
dialog. [Windows Credential UI](https://learn.microsoft.com/en-us/windows/win32/api/wincred/nf-wincred-creduipromptforwindowscredentialsw)
requests the current account on the secure desktop, with no generic
plaintext mode, prefilled password or save option. Successful entry
alone cannot authorize an operation. The client passes the returned
authentication package and its opaque serialization once to
[LsaLogonUser](https://learn.microsoft.com/en-us/windows/win32/api/ntsecapi/nf-ntsecapi-lsalogonuser)
over an untrusted LSA connection. It compares the resulting token's
user SID with the process user's SID. A different user, including another
administrator, cannot authorize the operation. The returned token is never
used for impersonation, launching processes or elevation.

The serialized buffer briefly resides in process memory. It is sensitive.
The client clears and frees it without unpacking it or forwarding it to
another agentenv process. Some providers and managed accounts restrict
interactive authentication. If Windows rejects a provider or the user
does not match, stop and check the account and policy. Keep the original
provider when `vault preflight --verify` cannot complete.

### Key storage and recovery

New ordinary and privileged keys use
[local-machine persistence](https://learn.microsoft.com/en-us/windows/win32/api/wincred/ns-wincred-credentialw)
for the current account. The encrypted authorization record uses session
persistence. The ordinary key retains the existing keyring target and
UTF-16 encoding. Direct credential entries keep their previous settings.
An earlier ordinary key remains readable. Verified status exposes
`ordinary_key_persistence` and recommends `vault rotate-key` for an
enterprise or session key. Verify the new generation and recovery options
before explicitly retiring the older keys.

Windows requires an independent owner check for new vault initialization,
migration, privileged edits, confirmed cleanup, every backup or export,
restore, upgrade, rotation and retirement. A batch confirms once before
reading originals and changing bindings. The preview remains read-only.
Normal access to existing ordinary slots does not require a confirmation
window. A [protected slot check](local-vault.md#authorization-and-delivery)
does not start the shared grant.

## Desktop limitations

The caller prepares a focused empty field. The adapter neither reads its value
nor verifies emptiness, uses the clipboard, clears it, presses Enter, clicks or
changes applications. Success is `input-sent`, not verified text or successful
login. UIA ValuePattern availability and read-only metadata are required; custom
or inaccessible controls fail closed. Held Ctrl/Alt/Shift/Windows keys are
rejected. An interactive desktop at a compatible integrity level is required;
there is no UAC/UIPI/secure-desktop bypass. Native input cannot atomically bind
focus checking to event dispatch: a small OS focus race remains. Keep the
application focused during delivery. Partial/failed input after the mutation
gate is exit 11, never an automatic retry.

UI Automation calls may block in another application. A username write
already in progress can finish during cancellation or cleanup. The worker
never receives the password. If the worker has not stopped after two seconds,
the CLI reports incomplete cleanup. The capabilities report distinguishes
compiled desktop support from per-target availability (`available: null`).

## Build and validation

Build natively with the Rust MSVC toolchain:

```powershell
cargo build --release --bins
cargo test --features test-support
cargo clippy --all-targets -- -D warnings
cargo clippy --all-targets --features test-support -- -D warnings
```

`tests/windows_credentials.rs` exercises the real Windows named-pipe/Job Object
boundary, provider errors, 255/8192-byte limits, Unicode, cancellation of provider
descendants, timeout, direct invocation refusal and bound askpass. Its native
Credential Manager case creates and deletes only a uniquely named synthetic
entry; existing credentials are never read or modified.

The two Windows labs require a debug build containing `test-probe.exe`:

```powershell
python -m pip install paramiko==4.0.0
python tests/windows_lab/ssh.py
pwsh -NoProfile -STA -File tests/windows_lab/desktop.ps1
```

Paramiko is test-only and is not a product dependency. The SSH lab binds only
loopback and uses ephemeral generated keys and synthetic authentication. It
checks native Windows OpenSSH public-key and password login, one-attempt bad
password refusal, pinned-host refusal before credential lookup and the helper
readiness protocol. Its server is a protocol fixture, not a real Unix sudo
server. The existing isolated Linux sudo/SSH labs remain the evidence for the
actual Unix helper and sudo policy behavior.

The WinForms lab is the destination owner: it reads back only its own synthetic
fixture text to check Unicode delivery. Production fill never reads back. Cases
cover text and password inputs, read-only and non-input controls, wrong PID,
executable restrictions and saved logins. Focus changes during lookup and
after username entry must both prevent password delivery. A headless service session
cannot establish interactive desktop support; run this fixture on an interactive
Windows desktop. CI failures must be reported, not converted into success.

Cross-compilation is useful for API/type/lint checking but is not runtime
Windows evidence. CI results and the exact native SSH version printed by the
lab determine the measured compatibility; no claim is made for every Windows
or OpenSSH version. Earlier release evidence remains historical and is not
retroactively changed by this implementation.

### Vault integration tests

The standard Windows job exercises real Credential Manager entries for
a temporary vault, including storage scope, the logon clock, grant reuse,
backup refusal, rotation, retirement and restoration. The unit test binary
scripts the consent decision only. The CLI tests run concurrent resolver
processes over native pipes against an isolated file store and control
the elapsed time to check the exact 24-hour boundary. A detached test checks
that the Hello owner stays hidden, the sign-in text fits its visible controls,
and both windows close on cancellation. It never operates system UI.

On a GitHub-hosted Windows runner, a separate test creates a temporary
standard user with a random password held in memory. Windows packs the
credential for the authentication call. The test checks that the returned
SID belongs to that user and that the runner rejects it for its own vault.
The test deletes the user on exit. This covers the Windows authentication
backend. Real credential provider prompts still require an interactive test.

On Windows 11 with Hello available, run `agentenv vault preflight --verify --json`
from a terminal and from a detached process. Check that only the system prompt
appears, with no extra agentenv window or taskbar button. Confirming should
return `verified`. Cancelling should exit with code 4, without a sign-in retry.
Neither check should start a grant.

To test actual Windows authentication on a Windows 10 or 11 desktop, run
the following command in a local session and complete the system prompts.

```powershell
cargo test --locked --lib credential::vault::privilege::windows::tests::interactive_windows_verification -- --ignored --exact --test-threads=1 --nocapture
```

The opt-in test uses a temporary vault and synthetic values. It creates
the vault, writes two privileged slots, requests one shared authorization,
uses the other slot, creates a separately confirmed backup and revokes the
grant. It never runs sudo or connects to a remote host.
