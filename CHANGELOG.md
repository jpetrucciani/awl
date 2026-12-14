# Changelog

All notable changes to `awl` are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.0.8] - 2026-12-14

### Added

- **MFA Serial Support for `sts assume`** (`src/cli.rs`, `src/client.rs`, `src/services/sts.rs`):
  - Added `--mfa-serial` (`AWL_MFA_SERIAL`) and validated that `--mfa-token` and `--mfa-serial` are provided together before calling AWS STS.
- **Streaming Multi-Record Output (`StreamEmitter`)** (`src/output.rs`, `src/services/logs.rs`, `src/services/sqs.rs`, `src/services/s3.rs`):
  - Emits valid single JSON arrays, non-repeating table headers, and bounded-memory streaming across paginated and `--follow` commands.
- **TLA+ Formal Verification & Release Automation** (`tla/`, `scripts/verify-tla.sh`, `docs/VERIFICATION.md`, `.github/workflows/ci.yml`, `.github/workflows/release.yml`):
  - Added `everystate` TLA+ models and broken-mutation checks for `s3 sync`, `logs tail`, and `sqs receive --delete`.
  - Consolidated `Cargo.toml` version-bump tagging, `CHANGELOG.md` validation/extraction, and GitHub Release publishing into a single atomic workflow.

### Changed

- **Performance & Memory Improvements** (`src/services/s3.rs`, `src/services/ddb.rs`, `src/services/sqs.rs`, `src/services/route53.rs`, `src/services/ec2.rs`, `src/output.rs`):
  - Streamed `s3 du` (O(1) memory), `s3 rm -r`, and `s3 ls`; parallelized multipart upload/copy parts and `s3 sync` source/destination listing; skipped redundant `HeadBucket` probes when `AWS_ENDPOINT_URL_S3` is set or source and destination share a bucket.
  - Switched SDK `sqs receive --delete` to `DeleteMessageBatch` (up to 10 messages per request).
  - Omitted DynamoDB pre-filter `Limit` when `--filter` is set so filtered queries/scans do not evaluate one item per HTTP request.
  - Used `list_hosted_zones_by_name` in `route53` zone resolution, zero-allocation ASCII case-insensitive filtering in `ec2 types`, and O(N) header collection in `output.rs`.

### Fixed

- **Broken Pipe Classification** (`src/error.rs`, `src/output.rs`, `src/services/s3.rs`):
  - Restricted exit-0 broken-pipe handling to stdout writes (`AwlError::BrokenPipe`) so broken pipes on child stdin (`docker login`) or TCP sockets (`sqs::QueryClient`) fail instead of exiting `0`.
- **`s3 sync --fail-fast` Resource Leak (Caught by TLA+)** (`src/services/s3.rs`, `tla/S3Sync.tla`):
  - Replaced `buffer_unordered` early `break` (which dropped in-flight futures and skipped `abort_on_error` / `.awl-partial` cleanup) with a `FuturesUnordered` drain loop that stops starting new transfers while letting active ones clean up.
- **`logs tail` Late-Ingestion Loss & `--limit 0` Underflow (Caught by TLA+)** (`src/services/logs.rs`, `tla/LogsTail.tla`):
  - Added a 10s lookback window with bounded deduplication in `--follow` mode so late-ingested multi-stream events are not permanently skipped, guarded `--limit 0` before polling to prevent `remaining -= 1` underflow, and avoided empty `event_id` collisions.
- **S3 Safety & Validation Fixes** (`src/services/s3.rs`):
  - Rejected `src == dst` in `s3 cp`/`mv` to prevent self-deletion, required non-empty object keys for object commands, bounded `--part-size` (`5 MiB..=5 GiB`) and multipart copy ranges, re-statted local files right before upload, encoded `CopySource` per path segment, dropped file handles before `rename()` in `download()` (Windows safety), and used unique length-bounded temp filenames.
- **Service, Output, & CLI Edge Cases** (`src/cli.rs`, `src/client.rs`, `src/error.rs`, `src/output.rs`, `src/services/`):
  - Preserved profile retry mode when only `--max-attempts` is set, ignored empty env vars, added numeric range/finite/overflow checks, escaped TSV tabs/newlines, avoided doubling trailing newlines in `--output plain`, preserved `<Body>` whitespace and switched to HTTP `POST` + IPv6 support in `sqs::QueryClient`, fixed `ddb` nested descriptor validation / non-finite numbers / deterministic key order, checked `session-manager-plugin` before `start_session()` in `ec2 ssh`, preserved OCI/multi-arch manifests in `ecr`, decoded all octal escapes in `route53`, escaped single quotes in `sts assume` exports, routed `aws sso` stdout to stderr, and fixed `local_aws stop` waiting in `default.nix`.

## [0.0.7] - 2026-10-22

### Added

- **STS Alias** (`src/cli.rs`):
  - Added `get-caller-identity` as a visible alias for `awl sts whoami`.
- **Binary Secrets Display** (`src/services/secrets.rs`):
  - Included base64-encoded `secret_binary` in `awl secrets get` output when a secret stores binary data.

### Fixed

- **S3 Bucket Regions & Large Copies** (`src/services/s3.rs`):
  - Resolved each S3 bucket's region via `HeadBucket` instead of failing with `PermanentRedirect`, and fixed cross-region and `> 5 GiB` multipart copies.
- **KMS, ECR, & SSO Fixes** (`src/services/kms.rs`, `src/services/ecr.rs`, `src/services/sso.rs`):
  - Fixed raw binary input handling in `awl kms decrypt`, redirected `docker login` stdout to stderr in `awl ecr login`, and skipped unreadable/corrupt cache files in `awl sso ls`.

## [0.0.6] - 2026-10-12

### Added

- **Typed CLI & Crane Nix Builds** (`src/cli.rs`, `default.nix`, `.github/workflows/ci.yml`):
  - Replaced stub CLI arguments with typed flags and subcommands across all services.
  - Added crane-based Nix derivations with cached dependency builds for Linux musl (`x86_64`, `aarch64`), Windows GNU (`x86_64`), and CI checks.

### Fixed

- **S3, SQS, & STS Correctness** (`src/services/s3.rs`, `src/services/sqs.rs`, `src/services/sts.rs`, `src/output.rs`):
  - Fixed correctness issues across S3, SQS, and STS operations and preserved JSON key ordering in structured output.

## [0.0.5] - 2026-05-18

### Added

- **Initial AWS Operations CLI** (`src/`, `data/ec2_instance_types.json`, `tests/`):
  - Core commands for `s3`, `sqs`, `sts`, `sso`, `ecr`, `ssm`, `secrets`, `logs`, `ec2` (including embedded instance type catalog), `lambda`, `ddb`, `route53`, `kms`, and shell `completions`.

### Fixed

- **STS IMDS Region Probing** (`src/client.rs`, `src/services/sts.rs`):
  - Avoided probing EC2 IMDS for a region during `awl sts` commands when no region is configured.
