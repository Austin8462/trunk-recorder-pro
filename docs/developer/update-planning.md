# Read-only application update planning

`trunk-pro update plan [--version VERSION] [--json]` inspects a stable application
release and its published package inventory. It does not contact a running recorder,
open its config, start radios, read its database/plugins, download a package archive,
or change files/services. The invoked executable's declared version is not proof
that an official release package is installed.

The command shares stable discovery with [`update check`](../command-line.md#update-check):
complete bounded pagination, strict SemVer, no drafts/prereleases, the same HTTP
error classification and retry headers. Its state is per invocation. It does not
refresh or replace a separate recorder's cache. Platform consumers can obtain a
coherent immutable observation of the check and catalogue without using dashboard
messages or triggering a network request.

## Target and package selection

The default target is the highest stable SemVer precedence. Multiple release IDs
at that precedence produce `targetAmbiguous`; the checker's existing display
selection remains unchanged. `--version` requests an exact stable SemVer, including
build metadata when present; one leading `v` is accepted. Duplicate releases for
that exact version remain ambiguous. A missing explicit target is an error.

A matching/ahead declared version produces `noUpgrade` without fetching package
metadata. An explicit matching/older target can be inspected, with `matching` or
`downgrade` comparison; this is not downgrade support. An invalid declared version
has `unknown` comparison. Unsupported OS/architecture mappings remain explicit.

Native CLI mappings are Linux x86_64/aarch64, Windows x86_64 and macOS universal
CLI (x86_64/aarch64). The macOS app and browser entries are validated as part of the
inventory but never selected as native CLI packages. Container/package-manager
ownership, permissions, migrations and installed compatibility are not assessed.

## Inventory and trust

The v1 `release-inventory.json` contract records `schemaVersion`, `repository`,
`sourceCommit`, `declaredVersion`, `packageVersion`, `tag`, `channel` and six
`artifacts`. Each artifact has `id`, `runtime`, `platform`, `architectures`,
`format`, `filename`, positive integer `size` and lowercase `sha256`. A mapping
`id` such as `linux-x86_64` is distinct from GitHub's numeric release-asset ID.
The inventory producer is an independent contribution; legacy releases can lack
it and checking/reviewing them continues to work.

The planner requires the exact known v1 fields/mappings and stable version/tag
relationships. It binds inventory bytes to the observed inventory asset's size
and optional GitHub digest, and each package record to one uploaded release asset
with the expected filename, size and optional digest. All six records must agree.
It re-reads release metadata before exposing a selected package and rejects an
observed identity/asset change. These reads are not a transaction or a lock on
future upstream assets; a downloader must revalidate independently.

`packageMetadataAvailable` means those published observations agree. JSON always
reports `archiveBytesVerified: false`, `publisherAuthentication: "notEstablished"`,
`installedProvenance: "notEstablished"` and `compatibility: "notAssessed"`.
`inventory.declaredSourceCommit` is an attributed build assertion, not a verified
Git tag relationship or installed source identity. Hashes are not signatures or
independent publisher authentication. There is no `safe`/`readyToInstall` result.

## Network and parser limits

Only the canonical public upstream GitHub repository is supported; there is no
URL/repository override or credential requirement. Existing dependencies and TLS
verification are reused. Discovery keeps its existing 60-second limit and disables
redirects for this command. The subsequent metadata phase has one shared 30-second
monotonic deadline, at most two release-detail reads and one inventory acquisition.
There is no automatic retry loop. A successful response exhausting quota prevents
another request before its retry time; error/cooldown messages omit fetched body
text and temporary signed URLs.

Release detail is capped at 1 MiB/1000 assets and inventory at 256 KiB. JSON rejects
duplicate keys at every depth, trailing data, more than 16 levels or 32,768 values.
V1 rejects unknown/missing fields, wrong types, non-integer/unsafe sizes, malformed
hashes and ambiguous mappings. Missing nullable fields do not become implicit null.
Only metadata is fetched. Inventory redirects permit at most three hops, with each
Location checked **before** the next request: HTTPS, no credentials/fragment or
backslash, the exact asset API/download URL or the exact GitHub release-assets
host/path. Loops, other hosts and downgrades fail. Existing plugin/interface
transport and install policy is unchanged.

## Output and exit status

Text and JSON use the same model. JSON has `schemaVersion: 1`, creation time,
declared runtime/platform, the shared check and snapshot, selected target,
comparison, assessment, observed inventory/package facts, retry time and exit code.
Handled failures remain JSON-readable with `--json`.

| Exit | Meaning |
|---|---|
| 0 | Diagnostic completed, including available metadata, legacy missing/unsupported inventory, unsupported platform or no upgrade. This never authorizes installation. |
| 1 | Retrieval/rate-limit/deadline/validation/source-change/stale-observation failure, or ambiguous default target. |
| 2 | Invalid arguments/requested version, absent explicit target or ambiguous explicit target. |

## Offline tests

`update_plan.rs` uses a producer-generated synthetic v1 fixture and injected
responses/clocks: native mappings, legacy/unsupported/invalid metadata, duplicate
keys/types/identities, response/depth/node limits, hostile redirects, source
replacement, deadlines, quota/cooldown handling, exact target ambiguity and unknown
provenance. A request spy allows metadata requests only; no archive is fetched.
Shared checker tests verify coherent cache-only immutable observations under
concurrent readers and failure/replacement. A loopback transport test verifies
Location is returned without following it. `tests/update_plan_cli.rs` exercises
real executable argument errors, structured failure JSON, help and version.

Later contributions own archive verification/staging, installation ownership,
backup/drain/apply/migration/recovery, durable operations and dashboard workflows.
