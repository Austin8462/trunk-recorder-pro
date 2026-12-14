# Application package planning and verified downloads

`trunk-pro update plan [--version VERSION] [--json]` inspects a stable release,
its selected package asset and `SHA256SUMS`. It is read-only: no archive request,
recorder/config/database access or file changes.

`trunk-pro update download [--version VERSION] --output DIR [--json]` explicitly
downloads that package into an **existing, caller-selected staging directory**.
It does not unpack, execute, install or restart anything. Use a directory you own
and keep other writers out. No default destination, overwrite option, repository
URL override or GitHub credential is required.

Both commands use the same immutable complete release observation and resolver.
They operate on the invoked executable's declared version, which does not prove
an official package is installed, and do not change a running recorder's cache.

## Target and package selection

Default selection uses the greatest stable SemVer precedence, excluding drafts
and prereleases. Multiple release IDs at that precedence are ambiguous.
`--version` selects an exact stable SemVer (including build metadata); one leading
`v` is accepted. Duplicate exact versions remain ambiguous. Missing explicit
versions are errors. Matching/ahead declared versions produce `noUpgrade` without
package requests unless an explicit version is supplied. Inspecting/downloading
an explicit older target does not establish downgrade or installation support.

The CLI selects its native CLI archive: Linux x86_64/aarch64 (including supported
64-bit Raspberry Pi), Windows x86_64, or macOS universal CLI for Intel/Apple silicon.
The shared resolver distinguishes macOS app DMGs and standalone browser archives;
it does not infer an app bundle from the host OS or expose speculative CLI options.
These mappings are not installation adapters. Docker images require their own
image/deployment-owner verification and are never treated as package archives.

Only the selected package must exist. Adding/removing an unrelated platform asset
does not invalidate it. The planner does not require `release-inventory.json`,
a fixed count of platforms or a new release-publishing workflow.

## Checksums and source observations

The selected filename must match one uploaded GitHub asset and one exact record
in `SHA256SUMS`. Checksums use GNU sha256sum text/binary records: 64 hex digits,
a space, a space or `*`, then a flat ASCII filename. CRLF is accepted; blank lines
are ignored. Malformed records, duplicate filenames (even identical duplicates),
paths, device names and missing selected records fail closed. Optional GitHub
SHA-256 asset digests must agree with fetched checksum bytes/selected checksum.

Release ID/tag/eligibility/publication identity, asset IDs, names, size, state,
URLs, update times and optional digests are observed. The resolver re-reads the
release before exposing a package, comparing the selected asset and checksum
asset. The downloader revalidates those facts again after streaming the archive.
Unrelated asset changes do not invalidate the selected pair. Observations are
not locks or guarantees about future upstream state or later local file writes.

`packageMetadataAvailable` means published observations agree; archive bytes have
not been checked. `archiveVerified` means actual downloaded size and SHA-256
agree and source revalidation completed. Hashes are not signatures, independent
publisher authentication, proof of installed provenance or compatibility checks.
Both commands retain `publisherAuthentication: "notEstablished"`,
`installedProvenance: "notEstablished"` and `compatibility: "notAssessed"`.
There is no `safe` or `readyToInstall` claim.

## Staging and cancellation

The downloader opens the selected output directory once. Directory-relative
operations (`cap-std`, including the fixed cap-primitives 4.0.3 line) keep later
writes within that opened directory if ambient paths/symlinks change. The selected
root is explicit filesystem authority, not a sandbox for the whole application.
The reported path is the requested destination; do not concurrently rename its
ancestors. This does not prevent another actor with the same directory authority
from changing a completed file; a future installer must verify it again.

Bytes stream in 64 KiB chunks into an exclusive random `.trp-download-*`
subdirectory (0700 directory/0600 file on Unix; inherited ACLs on Windows).
After hash/size/source checks and file sync, a hard link publishes the expected
filename without replacing any existing entry, including symlinks. Filesystems
without hard-link support fail closed; there is no overwrite-prone fallback.
The temporary link/directory are cleaned on completion or handled failure.

Ctrl-C/SIGTERM on Unix and Ctrl-C/Ctrl-Break on Windows request cancellation.
Checks occur around reads, before revalidation and before publication; blocked
network reads are bounded. Cleanup runs for handled cancellation. Hard kill,
power loss, directory permission changes or filesystem failure can prevent cleanup
and leave a private partial directory. No resume or crash-durable transaction is
claimed. Partial bytes are never announced as verified. Once a verified file is
published, cancellation does not undo it.

## Limits and transport

The canonical public upstream HTTPS repository is fixed. The existing TLS/HTTP
stack is reused with automatic redirects disabled for this path. Each redirect is
checked before the next request: exact selected API/download URL or GitHub's exact
release-assets host/path, HTTPS, no credentials/fragment/backslash, at most three
hops, no loops. Signed redirect queries and remote error bodies are not printed.
Plugin/interface update behavior is unchanged.

Discovery keeps its 60-second deadline. Planning metadata shares 30 seconds;
release JSON is at most 1 MiB/1000 assets and SHA256SUMS at most 256 KiB/1000
records. JSON rejects duplicate keys, trailing data and excessive depth/node count.
Acquisition, including its final source read, has 300 seconds, a 1 GiB archive cap
and 10-second per-network-read timeout. Monotonic budget/cancellation checks surround
I/O; they cannot interrupt an unresponsive filesystem syscall. No automatic retry loop bypasses quota
headers. Retry-After/exhausted-quota lower bounds retain the shared minimum wait.
A successful metadata response that exhausts quota can produce a valid plan with
a retry time; acquisition waits for a later invocation rather than bypassing it.

## Output and exits

Text and JSON share one model. The new JSON schema version is **2**: `checksums`
replaces the former inventory observation, and `stagedPath` reports the explicit
output when complete. `archiveBytesVerified` is true only on successful acquisition.
Handled failures produce JSON with `--json`, an assessment, retry time where known
and an exit code. Network checks happen only after argument/output validation.

| Exit | Meaning |
|---|---|
| 0 | Plan diagnostic completed, or download verified and staged. Planning can report missing checksums/package, unsupported platform or no newer version. |
| 1 | Retrieval, rate limit, deadline, validation, source change, staging failure or no downloadable package. |
| 2 | Invalid arguments/version or absent/ambiguous explicit target. |
| 130 | Catchable cancellation before publication. |

## Verification and future scope

Offline fixtures exercise selected-only platform mappings, stable ambiguity,
malformed/duplicate checksums and JSON, source replacement, digest conflicts,
redirect spies, deadline/quota rules and honest trust states. Acquisition tests
cover streamed corruption/length errors, read/write failures, cancellation,
source recheck, no-clobber races, symlinks and directory-relative writes. Loopback
transport checks verify actual streaming and no automatic redirect follow.
Real CLI tests cover help/version, argument errors and structured failures without
a running recorder or network fixture override.

Installation ownership, unprivileged workers, backup/drain/apply/migration,
platform-specific recovery, Docker/static deployment integration and dashboard
operation workflows remain later work within the complete updater design.

## Internal preparation and transaction foundations

The future installer has internal preparation/recovery components; they add no
public command, install button, target enrollment or supported installation path.
The commands above keep their existing read-only/download-only behavior.

`update_prepare.rs` consumes the selected internal plan, not a diagnostic JSON
file as authority. It snapshots the staged archive while rechecking its size and
SHA-256, then checks the complete private snapshot before extracting only
`trunk-pro`. A second pass verifies the same executable digest. Linux x86-64 and
ARM64 package layouts are recognized; this does not establish ARM execution.
Package scripts, service files and host setup are never executed or installed.

Preparation allows one exact package root and flat regular files. It rejects
path escapes/aliases, backslashes, duplicate or case-conflicting names, links,
devices, sparse files and GNU/PAX extension entries. Unsupported layouts fail
explicitly. Both passes bound entry counts (128), each file (1 GiB), total
regular-file bytes (2 GiB), decompressed headers/padding (an additional 1 MiB),
time (300 seconds) and cancellation. Gzip trailers and concatenated members are
checked rather than trusting the first tar end marker. Output stays in a private
random directory: Unix mode 0700, candidate mode 0600. Archive ownership and
special permission bits are not restored. Drop attempts cleanup; hard kills,
power loss and filesystem errors can leave private preparation files.

`update_transaction.rs` separates versioned records/recovery decisions from the
Linux filesystem store. In an explicitly granted trusted directory, it retains
verified `old` and `new` copies, one stable per-target OS lock inode and up to
eight append-only records (16 KiB each). Each record binds selected release/asset,
archive/executable hashes, previous executable and preceding record digest.
Intent and completion are separate durable steps; file and directory sync errors
are failures. The record chain detects accidental damage; it is not a signature
or protection against an actor who can rewrite this trusted directory.

Restart reconciliation checks actual file hashes. It distinguishes ready,
switch completed but not recorded, candidate awaiting application validation,
restore pending, restored and manual recovery. Missing/changed files, malformed
or incomplete records, unknown schemas, gaps or chain conflicts fail closed.
An incomplete new record never overwrites the last good record. Existing
transactions are not overwritten or pruned by this milestone. A stable lock is
never unlinked on release; the OS releases it even after abrupt process exit.

Only the disposable Linux test adapter performs file replacement. It uses the
real preparer/store and synthetic non-executed bytes. It is not a working recorder
installer: there is no data backup/restore, migration transaction, recorder
shutdown acknowledgement, surviving worker enrollment, restart or health check.
A file swap or old executable restoration does not establish safe application
recovery after shared-data migrations. Tests of sync boundaries/abrupt process
exit are not physical power-loss certification. Directory-sync support is
Linux-specific; other adapters require their own tested filesystem semantics.

All roots must be trusted and kept free of concurrent non-cooperating writers.
Directory capabilities preserve authority through ambient path replacement, but
are not a sandbox against the same OS user. No root helper, permission weakening,
Docker socket, static-host authority or existing installation migration is added.
Actual Linux apply and Windows/macOS/Docker/browser acceptance remain later gates.


## Isolated Linux installation pilot

`trunk-pro update pilot` is an experimental, one-shot Linux x86_64 laboratory,
not an installer for an existing recorder. Use the feature binary outside the
managed target to run these commands. Keep that controller binary for recovery:
current official releases do not include the experimental updater.

```bash
# Choose a NEW child directory of a private, user-owned parent, and a free port.
trunk-pro update pilot init --root /absolute/private/parent/pilot --port 48421
trunk-pro update pilot status --root /absolute/private/parent/pilot
# The archive must match a fresh canonical release plan and published SHA256SUMS.
trunk-pro update pilot apply --root /absolute/private/parent/pilot --version 0.7.2 --archive /absolute/staging/trunk-pro-0.7.2-linux-x86_64.tar.gz
trunk-pro update pilot status --root /absolute/private/parent/pilot
```

Enrollment creates generated, non-sensitive configuration and a SQLite fixture;
it never adopts an installation, requests root, runs package scripts or changes
system services. Anonymous HTTP access is listen-only on loopback; no real login
credential is created. Sources, surveys, plugins, PostgreSQL, changed configuration,
external mutable paths, symlinks, hard links and unsupported layouts are refused.
The first pilot proves idle-recorder persistence, not draining active calls or
plugins. Data is bounded to 256 MiB/1,024 entries/eight path components; use a
local filesystem supporting directory fsync and atomic same-filesystem rename.
The OS account, its primary group and root must be trusted; this pilot does
not isolate their filesystem mutations. Other writable ancestors are refused.
The Linux pilot child also refuses outbound connects and Internet datagram/raw
sockets with a mandatory seccomp filter, preventing normal DNS/mDNS/probes from
leaving the fixture. The controller alone performs release HTTPS requests. This
is a fixture network restriction, not a hostile-code sandbox; unsupported kernels
refuse startup rather than silently dropping the restriction.

The independent CLI controller starts the enrolled recorder, obtains positive
config/store acknowledgement over a bounded inherited Unix socket pair, and
waits for its actual child to exit. In this controlled idle fixture, startup
waits for history loading and suppresses background backfill/monitor/plugin-hold
producers before the store barrier; normal recorder startup is unchanged. It snapshots the entire data tree, including
SQLite WAL files, checks the restore point and binds its manifest into versioned
transaction records. The old binary is retained. It then re-verifies and replaces
the binary, starts the target, and checks child executable identity/hash, owned
listener, declared version, API/store readiness and preserved fixture records.
The target is stopped after the proof; the installed executable, data, recorder
log, failed data and recovery evidence remain. A successful command is not a
running deployment, provenance signature, repeated self-update test, dashboard
install flow, or power-loss certification.

Recovery first refuses a store still held by another recorder; it never stops a
process from a recorded PID or renames an independently running writer’s data.
All managed starts/updates go through the one-shot controller; directly launching
the enrolled executable is outside this experimental workflow.

On startup/migration/health failure the controller restores matching fixture data
before restarting and checking the old binary. A crashed controller kills its
child; that child retains the target lease until it exits. Never signal a PID
from a record or remove a lock to clear contention. Reconcile with the retained
feature controller:

```bash
trunk-pro update pilot recover --root /absolute/private/parent/pilot
```

Corrupt, partial or ambiguous evidence requires manual review; do not delete or
edit records to force a pass. There is one retained transaction per enrollment;
retirement/repeated updates are not implemented. Fault tests may select
`--fail-after drain|backup|switch|health|crash|child-crash` on `apply` in disposable targets.
`crash` exits 99 immediately after replacement, without Drop; `child-crash`
exits 99 while the healthy candidate is still running, exercising parent-death
termination and inherited lease release. Run recovery next.
Failures before a complete restore point never authorize replacement.
Other Linux architectures, macOS, Windows, Docker, browser installations and
existing-install migration need their own adapters and acceptance.
