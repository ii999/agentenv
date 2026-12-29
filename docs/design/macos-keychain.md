# macOS Keychain access

Direct credentials have independent Keychain items. The
[encrypted local vault](local-vault.md) uses a generic password item for
each generation's ordinary key. A separate Internet password item holds
its privileged key when needed. A third item records the active grant.
Credential definitions can mix direct and vault storage in one profile.

## Identity and process boundaries

The macOS Keychain provider uses an on-demand `agentenv-keychain-helper`.
The helper performs native Keychain operations, verifies local identity
and handles the privileged domain. Each invocation serves one operation
and exits. It installs no daemon, network listener or launch agent.

The current login-Keychain implementation supplements ordinary application
access controls with a partition record. Self-signed executable partitions
include a code-directory hash. Retaining a certificate and designated
requirement therefore does not by itself preserve access when executable
contents change. The active helper's exact signed file remains unchanged
across ordinary CLI installs and updates. Main executable changes do not
change the process that accesses credentials.

The private IPC endpoint is an inherited connected Unix-domain socket on file
descriptor 3. The helper validates the socket family and peer user before
accepting a request. Request metadata and secret payloads are framed
separately. Metadata serialization cannot serialize a `Secret`. The native
Keychain data-length boundary is retained, including Unicode and multiline
values. Both sides validate external frames and wrap secret buffers in
zeroizing containers. The helper receives no secret in argv, its environment,
stdout, stderr, or files. Its environment retains only process and locale
settings needed by macOS, plus debug-only test controls in test builds.

The helper checks the parent socket for closure while Security.framework is
waiting. Cancellation of the parent terminates the helper instead of leaving
an orphaned authorization window. Confidential resolver process-group
cancellation remains responsible for the full resolver subtree.

The permission boundary is the logged-in user. Other processes running as that
user can already invoke agentenv with a chosen consumer and edit user-owned
credential definitions. The helper does not authenticate the calling
application or claim isolation from arbitrary same-user execution.

## Local signing identity

Each user installation has a native, nonextractable RSA signing private key
and a retained self-signed code-signing certificate. The key permits signing
by the enrolling executable and `/usr/bin/codesign`. It is sensitive and does
not permit decryption, derivation, or unwrapping. Other programs receive no
direct private-key access. An authorized same-user caller can still invoke
codesign, consistent with the existing user-level permission boundary.

The private key never leaves the Keychain. A public certificate encoder asks
the native key to sign certificate data; it does not generate or export a
plaintext private key. The certificate contains digital-signature usage,
non-CA constraints, and a critical code-signing extended usage. No system
trust roots or Keychain partition lists are changed.

An owner-only `signing.toml` receipt records a random enrollment serial before
key creation and the exact certificate before certificate import. Pending
enrollment can recover with its original key. A deleted certificate can be
restored from its saved bytes after matching the public key. Missing enrolled
private keys, conflicting keys, and mismatched recovery metadata fail
explicitly. A new same-named certificate would not preserve identity.

Staged executable signatures bind a fixed role identifier to the certificate
leaf hash. Signature verification checks executable contents and the exact
designated requirement using public data only. It works while the signing
Keychain is locked. The source CLI signs separate staged copies and never
modifies its running executable inode.

## Installation and updates

User data lives under `XDG_DATA_HOME/agentenv/macos-keychain`, with
`HOME/.local/share` as the default data root. The directory and receipts are
owner-only. An installation lock serializes enrollment, signing, and helper
replacement; a credential operation holds a shared lock through its helper
exchange.

The install script verifies the release archive checksum and executable
identities, copies the bundle to a separate staging directory, and invokes
the downloaded CLI to prepare local signatures. The updater performs the
same preparation after download verification and before replacing installed
executables. Existing bundle rollback remains responsible for restoring
companions if main-executable replacement fails.

The release's helper candidate is installed beside the CLI. It is separate
from the active credential helper in the user data directory. A compatible,
verified active helper is preserved byte-for-byte during ordinary updates
and reinstalls. The receipt pins its SHA-256, signing identity, and protocol.
Runtime access verifies the receipt and signature before starting it.

Credential operations acquire an existing verified helper under the shared
installation lock. Missing, invalid, and partial installations fail before any
credential request is sent. Credential reads and writes do not enroll identities
or install executables. The dedicated helper alone exposes its private serving
entry; the main CLI does not provide a substitute server.

Installation and explicit setup require a dedicated helper source. They open
and copy the selected file once into private staging, validate its helper
identity, and sign only the staged inode. Missing or invalid source files fail
explicitly. The local signing identity and helper are created only through
installation, update preparation, or explicit setup.

`agentenv keychain setup` enrolls a missing installation or verifies an existing
one. `--from` selects an explicit candidate. `--replace-helper` authorizes an
intentional replacement and reports its reauthorization consequence. A modified
active helper is not silently replaced during a credential read or ordinary
update. Helper compatibility changes require an explicit upgrade decision;
maintainers must not preserve an implementation that a security fix requires
replacing.

### Protocol and operation revisions

The receipt's `protocol` value covers the frame format and the receipt
itself. Every credential operation refuses a helper whose receipt records a
different protocol, so raising it forces `--replace-helper` on every
installation. Additive operations therefore stay within protocol 1 and raise
the helper's operation revision instead (`REVISION` in `src/macos/protocol.rs`).
The `--identity` line stays `agentenv-keychain-helper 1` for every revision,
because released updaters compare a downloaded helper's identity byte for byte
before preparing a bundle. Helpers from revision 2 on print their revision for
`--revision`. A revision 1 helper refuses that argument with exit status 1 and
no standard output, which the client reads as revision 1.

Revision 2 adds a `delete` request. It locates the generic password item
without reading its secret, deletes it, and reports whether an item existed.
Revision 3 adds a `create` request for migration. It calls
`SecKeychainAddGenericPassword` directly. A duplicate item produces an
`occupied` receipt, so the client can read and compare the destination to
recognize an earlier interrupted migration. An unconfirmed save leaves the
original definition in place. The regular `store` request still supports
overwriting an item when explicitly setting or rotating it.

Revision 4 adds a vault operation on the same private channel. An
ordinary vault enrollment needs revision 3 for create-only storage.
Privileged access, identity-gated backup and export, key rotation, legacy
upgrade, restore and key retirement require revision 4. An ordinary lookup
continues to use the generic read request.

Revision 5 adds a single-request `authorize` operation for `vault unlock`
and `vault renew`. Its payload is one sealed slot. Its successful reply
contains only remaining seconds. A diagnostic or administrative session
cannot switch to this operation. Revision 4 helpers continue to support
first-use authorization, verified status and revocation.

Vault diagnostics can verify several slots from the same generation on one
channel, returning only success, a classified failure or remaining seconds.
An authentication request can return one validated password after Touch ID
or a valid shared grant. Administrative requests begin with a fresh identity
check and one purpose. Backup can read protected values for one generation.
Export can read one value. Source comparison returns a match result, and
rotation returns ciphertext under the new key. Other operations cannot
reuse those confirmations. Payloads travel outside JSON. Closing the
channel ends the operation.

Privileged key and grant items use the file-based Keychain's Internet
password class with server `vault.agentenv.invalid`, SSH protocol, port 22,
an empty path and distinct account prefixes. The server is a local
selector. No network request is involved. These items do not match the
generic password operations of older signed helpers. The helper enforces
LocalAuthentication policy as described in
[Authorization and delivery](local-vault.md#authorization-and-delivery).

Before sending a request that needs a newer revision, the client runs the
verified installed helper's `--revision` while holding the shared
installation lock. A lower revision fails with the `helper-outdated` reason
and the request is never sent, because an older helper rejects an unknown
request by closing the channel without a structured reply, which the client
could not tell apart from a transport failure. Reads and stores never probe
the revision, so a preserved revision 1 helper keeps working after an update.
`agentenv keychain status` and `setup` report the installed revision. A
deletion whose reply is lost is reported as unconfirmed, and an item that is
already absent is not an error.

`credential remove --delete-stored` writes the config file without the
definition before it asks the helper to delete the item, so no failure leaves
a definition whose item is gone. A deletion the helper refuses restores the
previous config file, provided the file still holds exactly what the removal
wrote. An unconfirmed deletion keeps the definition removed, because the item
may already be gone. The removal holds the config write lock from loading the
file until the deletion has an outcome, including while the helper waits for
the system unlock window, so no other agentenv command can add a definition
that reads the item being deleted.

Switching an existing credential from direct CLI access to the helper can
require a one-time item authorization. A genuine helper executable update
can require authorization again. A local signature is not an Apple Developer
ID signature and does not provide Gatekeeper notarization.

## Lock state and diagnostics

Diagnostic commands read state without resolving credentials, enrolling an
identity, or displaying a password window. Keychain lock state, graphical
session access, and process interaction permission are separate observations.
Settings that cannot be read while locked remain unavailable in the report.
An overridden home directory can affect native default-Keychain selection;
a missing default Keychain is distinguished from a missing credential.

Before a credential operation, the helper checks the Keychain's lock state.
When locked and interaction is available, it requests `SecKeychainUnlock`
without providing a password. macOS owns the unlock window and password input.
After successful unlock the original operation continues. If locking races the
first operation, one authentication-failed operation may resume after a
confirmed unlock. Item denial on an unlocked Keychain does not trigger a
lock/unlock cycle. Cancellation and unavailable UI remain explicit failures.

Structured failures carry an operation, reason, optional OSStatus, and available
session/lock observations. They contain no provider output or credential
values. These diagnostics survive the confidential resolver, filling, and
authentication boundaries; arbitrary command-provider failures retain their
existing redaction. A lost store acknowledgement reports an unconfirmed save
because native storage may already have completed.

## Verification

Native signing and helper tests use disposable Keychains, independent
bootstrap processes, synthetic credentials, and explicit cleanup. They cover
identity recovery, nonextractability, signature and helper integrity checks,
long-value round trips, lock diagnostics, unavailable interaction, and lost
store acknowledgements. The fixtures temporarily register their Keychains in
the user's search list so `codesign` can resolve the signing identities. They
preserve the default Keychain and other search-list entries, serialize registry
changes across test processes, and remove only their own entries at cleanup.

A fresh disposable Keychain can use an older format that lacks partition
checks. It cannot establish login-Keychain authorization continuity. The
explicit native lab runs the actual installer and updater against a loopback
release fixture, creates and reads one uniquely named synthetic login item,
and confirms that the item contains a code-hash partition. It changes the main
executable while preserving the active helper, reads the item with UI disabled,
and checks unrelated-code refusal. An intentional content-changing helper
upgrade is a negative control. The original helper removes the synthetic item
after the experiment.

Release publication depends on a packaged-artifact gate for every target.
The gate serves the actual production archive through a loopback release
mirror, runs latest installation, forced self-update, and pinned reinstallation,
and checks executable identities. macOS runs also check active-helper bytes,
public receipts, signing identity, and synthetic credential access. A separate
incomplete installation must refuse credential reads and writes without
creating helper state or substituting the CLI. Manual branch
workflows run these same gates without publishing. A post-publication smoke
test exercises the public download path and actual update.

The lab's signing identity and installation state remain disposable. The login
Keychain itself is never locked, reset, or reconfigured by the lab. System
unlock-window verification uses a separate disposable Keychain.
