# Local credential vault

The vault gives ordinary credentials and authentication passwords independent
keys while keeping a single active file. Ordinary lookups can continue when
the privileged key is unavailable. The direct `keychain` provider remains
available for credentials with their own access rules. See the
[CLI guide](../../README.md#encrypted-local-vault) for the upgrade, migration
and recovery commands.

## Storage and access

One user data directory contains one active vault. On Unix the file lives at
`$XDG_DATA_HOME/agentenv/vault/credentials.aev`, or
`~/.local/share/agentenv/vault/credentials.aev` when that variable is empty or
unset. Windows uses `%LOCALAPPDATA%\agentenv\vault\credentials.aev`. The base
directory must be absolute. Changing `AGENTENV_FILE` selects a configuration
without changing the data directory. All configurations in the same directory
therefore share the same slot namespace.

```toml
[credentials.registry]
description = "Registry access token."
provider = "vault"
slot = "registry"
inject_as = "REGISTRY_TOKEN"
```

Slot names follow the same rules as credential names. An omitted slot defaults
to the definition name. Adding a definition does not unlock the vault. A
default slot can already contain a value left by a removed definition or
used by a different configuration. Check the slot before use. Renaming a
definition pins the old slot and updates the recognized
`credential://` references. Two definitions can refer to one slot and apply
different usage or expiry policies to the same value. The command
`credential refs NAME` identifies aliases in the current configuration.
Removing a definition retains the stored value unless the caller explicitly
requests deletion. A retained slot appears as unbound when the active
configuration no longer uses it. To use it again, add a definition with
`--provider vault --slot SLOT` and verify it before entering a new value.

A slot with `sudo` or `ssh-password` usage belongs to the privileged domain.
All other slots belong to the ordinary domain. An authenticated label in the
file identifies each slot's domain. The resolver checks that label against
the requested use. Config validation rejects aliases across domains, and a
usage edit cannot move a bound slot from one domain to the other. Replacing
or deleting a stored value also requires a matching domain.

Each generation has a random 16-byte identifier. Two independent random
32-byte keys protect its data. The ordinary key protects the outer file,
which contains ordinary values, sealed privileged values and metadata. Its
generic password service is `io.github.ii999.agentenv.vault.v2` and the
account is the hexadecimal generation identifier. The privileged key is
enrolled when the first privileged slot is stored. A missing key for existing
data is a recovery error. Both keys are read back after enrollment. The
configuration, private resolver and cleanup records reserve the internal
key namespaces.

## Authorization and delivery

On macOS, the [signed credential helper](macos-keychain.md) keeps the
privileged key and an encrypted grant in distinct file-based Keychain
Internet password items. Older generic password requests cannot select
that item class. Only the helper opens live privileged ciphertext. It can
deliver a single authentication value, check a slot without returning its
contents, compare a retained original, or re-encrypt a slot for a new key
generation. The privileged key and the grant stay in the helper.

For the first use, the helper evaluates the
[biometrics-only policy](https://developer.apple.com/documentation/localauthentication/lapolicy/deviceownerauthenticationwithbiometrics)
on a fresh context, requires Touch ID and sets
[allowable reuse](https://developer.apple.com/documentation/localauthentication/lacontext/touchidauthenticationallowablereuseduration)
to zero. Cancellation, lockout, a different biometric type and unavailable
interaction all prevent delivery. The helper validates the selected slot
before saving the grant. The clock starts at successful authentication.
Independent resolvers serialize the first request with the vault lock.

`vault unlock` and `vault renew` take the same exclusive lock. The helper
validates a sealed privileged slot from the active generation and checks
the grant. Unlock reuses a live grant. Renewal requires a live grant at
the start of the request. Starting or renewing a grant requires the same
fresh identity check as first use. The helper writes the replacement only
after confirmation and returns the remaining seconds without delivering
a password. The CLI projects that duration onto local wall time for
scheduling. Neither the projection nor the time zone affects enforcement.

One grant covers every privileged slot in the generation and expires
after exactly 86,400 seconds. The record binds the effective user, boot
session UUID and original continuous timestamp. The generation and purpose
are authenticated with the record. On macOS `CLOCK_MONOTONIC_RAW` supplies
[elapsed time including sleep](https://developer.apple.com/documentation/kernel/1646199-mach_continuous_time).
Reuse never refreshes the start time. Screen locking and sleep keep the grant
in force until its deadline. A separate Keychain lock can still require an
unlock. A new boot, a different user or an earlier clock reading cannot
reuse the grant. A damaged record blocks delivery until it is removed with
`vault lock`. The helper checks the remaining time again before release.

On Windows, the client or resolver requests Windows Hello on the interactive
desktop with a hidden owner window. On Windows 10 or when Hello is unavailable
before the challenge, agentenv can show a window offering Windows sign-in for
the same account. The [Windows verification policy](windows-port.md#windows-vault-verification)
describes the preflight, SID check and refusal paths. Credential Manager
holds both new keys on the local machine and the grant for the current
logon session. The time source is `QueryInterruptTime`, which includes
suspend time. The logon identifier and desktop session bind the grant.
Windows verifies identity before initialization, each migration and
confirmed removal of originals, including ordinary-only selections.
Unsupported platforms refuse operations requiring identity verification.

Every backup, export, restore, upgrade, rotation and key retirement requires
a fresh check. Privileged edits, migration and removal of retained privileged
originals also require confirmation. The macOS helper uses a separate
[device-owner evaluation](https://developer.apple.com/documentation/localauthentication/lapolicy/deviceownerauthentication)
for each operation. It can accept the account password. The operation's
purpose limits the requests available on its short-lived channel. Such
confirmation neither starts nor extends a sudo grant.

A `run` or `doctor --resolve` snapshot holds ordinary values and privileged
ciphertext, or the failure from opening the vault. The runner drops the
snapshot before launching the target. Verified inventory, `credential check`
and doctor diagnostics can validate a sealed slot inside the helper. These
operations never issue a privileged password or start a grant. A successful
check establishes local readability. It cannot predict whether a later
identity check or remote login will succeed.

For fill, sudo and SSH password delivery, version 5 of the private resolver
protocol carries a vault slot, the purpose and the applicable byte limit.
The child returns just the requested value or a typed failure. Usage,
destination, lifetime and value checks still apply. A fill request cannot
open the privileged domain, including during a grant.

### Trust boundary

An ordinary key and its file expose the ordinary values, slot names and
retained source selectors. Opening protected values also requires the
privileged key. macOS enforces the identity policy through the signed
helper's behavior. The file-based Keychain uses its own access controls.
See [Apple TN3137](https://developer.apple.com/documentation/technotes/tn3137-on-mac-keychains)
for the distinction from data protection Keychain access control.

The logged-in account and its ability to invoke agentenv remain trusted.
A process running under that account can invoke the resolver during a grant.
The socket verifies the user, without authenticating a specific calling
application or destination. Protect the account, signing identity, config
and consumers. Older copies of the same generation can be replayed. Retained
direct originals and version 1 recovery copies keep their earlier access
rules. A portable archive and its passphrase permit offline recovery of
every slot, including privileged ones.

## File format

The file starts with an eight-byte type and version marker followed by a
16-byte random identifier for live files or salt for backups. The next
24 bytes hold a new random nonce for each write. The remainder holds
ciphertext followed by a 16-byte authentication tag.
[RustCrypto XChaCha20-Poly1305](https://docs.rs/chacha20poly1305/0.10.1/chacha20poly1305/)
authenticates the marker and identifier or salt as associated data. The
nonce is the AEAD nonce. The live marker is the ASCII string `AEVAULT`
followed by byte `0x02`. The portable marker is `AEBACKU` followed by
`0x02`. Version 1 uses the same markers with final byte `0x01` and a single
layer of encryption. Each operation checks the file type and version.

The authenticated plaintext starts with the length of a JSON index in bytes
as a little-endian unsigned 64-bit integer. Each index row has a slot name,
a byte length, an optional privileged flag and the original service and
account when retained. Values follow the index in row order. Ordinary
values use UTF-8. A privileged row holds a Base64url encoding without
padding of a new 24-byte nonce and authenticated ciphertext. Its inner
XChaCha20-Poly1305 message authenticates the bytes `agentenv-privileged`,
version byte `0x02`, generation identifier and slot name. The authorization
record uses the reserved label `sudo/grant`, which is invalid as a slot.

The decoder rejects duplicate slots, invalid values, invalid selectors,
inconsistent lengths and trailing bytes. Portable backups omit source
selectors and reject any supplied by an archive. Credential values stay in
secret buffers outside the JSON serializer. File writers receive ciphertext
only.

A portable backup uses an independent key derived from its passphrase and
random salt with Argon2id version 1.3. The format fixes the output at 32
bytes, memory at 64 MiB, passes at three and lanes at four, following the
[second profile in RFC 9106](https://www.rfc-editor.org/rfc/rfc9106.html#section-4).
In a version 2 archive, protected slots are sealed again with the archive
key and the salt in place of the live identifier. This preserves the domain
label for restore. The archive relies on the passphrase for both domains
and contains neither live key nor a reusable grant.

The CLI prompts without echo and requests the passphrase twice when
creating a backup. `--passphrase-stdin` reads a private pipe to EOF, strips
one final LF or CRLF and requires a nonempty single-line UTF-8 passphrase
without NUL. This option leaves system identity confirmation in place.
The CLI accepts no passphrase argument. Choose a high-entropy passphrase
and store it separately.

## Updates, migration and deletion

On Unix the vault directory and regular files must belong to the effective
user and deny group and other access. Hard-linked files and symbolic links
are refused. Windows uses the permissions of the user's local data directory
and refuses reparse points on the vault directory, file and lock. Cooperative
readers take a shared lock on `.lock`. Writers take an exclusive one. An
operation that needs the configuration lock takes it first. Writers check
the previous ciphertext again before publication, flush a sibling private
file and publish it atomically. A new file must have an unused path. A
portable backup on a volume without exclusive rename, such as an exFAT
drive on macOS, is written in place at that unused path. An interrupted
write can leave a partial file there, which fails authentication. As
with configuration writes, syncing the parent directory on Unix is best
effort. A successful readback confirms the current file contents. It cannot
guarantee persistence of directory changes after sudden power loss.

Migration selects definitions from a single configuration. Preview reads
only this configuration. A batch reads each distinct original once, checks
the value against each selected use and records the source selector inside
the encrypted slot. Explicitly migrating just one alias splits it from the
remaining direct definitions. Selecting all aliases together preserves a
shared slot. An existing occupied slot can be reused for a retry only when
the value and recorded source match and no other definition owns it.

The writer authenticates the saved file, compares the decoded entries with
the intended copies, checks expiration again and publishes the edited
configuration only if its original bytes are unchanged. Failure can leave
an unbound encrypted copy. The original remains available. A process
interruption after enrollment can leave an unused random keychain item.
Use `vault status --verify` to inspect the active file before retrying.

Cleanup defaults to a preview of encrypted source records. Slots copied
from one original in separate commands are grouped by their platform item
identity. An exclusion by name or authentication usage protects that entire
group. The preview lists the names and slots affected by each deletion.
Deletion requires `--yes`. The command rejects an original referenced by
another direct definition, compares the original with every recorded copy,
checks the configuration and vault again, and retires all matching records
together after the original is gone. A changed original or a rotated vault
value stops deletion. An already absent original needs no deletion.
A failed batch reports the completed count. If a deletion was unconfirmed,
check the original before retrying. A preview can still show a retained
record whose original was independently removed.

Only the selected configuration participates in these checks. Other
applications, other configurations and direct edits do not take these locks.
A change after the last comparison can race the platform deletion. Check for
other users of an original and avoid concurrent edits during cleanup.
Keep originals whenever independent use is uncertain.

## Upgrade and key rotation

An ordinary read refuses version 1 because opening it would also expose
authentication passwords. The legacy generic password service is
`io.github.ii999.agentenv.vault.v1`. An authenticated `vault upgrade`
classifies slots using the selected configuration. Its preview shows only
the configured and explicitly supplied bindings. Every unbound legacy slot
requires an explicit `--ordinary-slot` or `--privileged-slot` assignment.
Conflicting original selectors or domain aliases stop the operation. The
writer locks an existing configuration before taking the vault lock and
checks for edits before publication. The same rules apply to a version 1
portable archive. Version 2 archives supply their own domain labels.

`vault rotate-key` creates a new generation without changing the credential
values, names, receipts or policies. It authenticates both domains, enrolls
fresh keys and verifies staged ciphertext against the new keychain items.
On macOS the helper re-encrypts protected values internally. Upgrade,
rotation and replacement restore preserve the exact previous file, keep
the previous keys for rollback and revoke the previous version 2 grant.
Publication switches the active file once. A new read checks both domains
after publication. If that verification fails, agentenv tries to restore
the previous ciphertext and reports whether rollback succeeded. An
interrupted operation can leave unused keys or a duplicate recovery file.

After checking the new vault and independent recovery options, the user
can retire a generation with `vault retire-key PREVIOUS_FILE --yes`.
Only a private, preserved file in the active vault directory is eligible.
The command verifies the active vault, rejects its current generation,
authenticates the previous file with its own key and requests separate
identity confirmation. It removes the old grant and any privileged key
before removing the ordinary key. Retrying after partial failure can finish
remaining deletions while the old ordinary key is still available. Every
live-format copy dependent on the retired keys becomes unreadable. Keep
the old generation until this consequence is acceptable.

## Recovery

Keep the configuration and the portable archive separately. The archive
contains all slots, including unbound ones, without provider policies,
direct keychain items, cleanup records or the live keys. Backups require
an unused output path. Restore authenticates the archive before enrolling
fresh keys.

A wrong passphrase or damaged archive leaves the current vault intact.
Missing or expired configuration bindings still require attention after a
successful restore.

An existing vault requires explicit `--replace`. The command saves the exact
previous ciphertext as `previous-<random>.aev` beside the active file and
leaves the previous system keys in place. That copy requires its original
keychain items. It is a live-format file, so portable restore rejects it.
To revert, stop all vault users, preserve the current file and configuration
separately, put the previous encrypted file back at the active path with
owner-only permissions and restore the matching configuration. A version 1
copy requires the corresponding older CLI or an authenticated upgrade before
normal use. Run `vault status --verify` with the matching version. If the
original keychain items are lost, use
a portable backup and its passphrase or recover the credentials from
retained originals or their issuers.
