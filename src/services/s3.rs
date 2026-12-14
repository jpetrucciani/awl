use std::collections::{BTreeMap, HashMap};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

use aws_sdk_s3::presigning::PresigningConfig;
use aws_sdk_s3::primitives::{ByteStream, Length};
use aws_sdk_s3::types::{CompletedMultipartUpload, CompletedPart, Delete, ObjectIdentifier};
use aws_types::region::Region;
use futures::stream::{FuturesUnordered, StreamExt};
use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::Serialize;
use tokio::io::AsyncWriteExt;
use walkdir::WalkDir;

use crate::cli::{
    Globals, PresignMethod, S3Command, S3CpArgs, S3GetArgs, S3LsArgs, S3PresignArgs, S3PutArgs,
    S3RmArgs, S3Subcommand, S3SyncArgs, S3UriArgs,
};
use crate::client::AwsContext;
use crate::error::{AwlError, Result};
use crate::output::{self, Output, StreamEmitter};

const MIN_PART_SIZE: u64 = 5 * 1024 * 1024;
/// Largest single part or CopyObject/PutObject size S3 accepts (5 GiB).
const MAX_PART_SIZE: u64 = 5 * 1024 * 1024 * 1024;
const MAX_PARTS: u64 = 10_000;
const DELETE_BATCH: usize = 1000;
const PART_CONCURRENCY: usize = 8;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Eq, PartialEq)]
struct S3Uri {
    bucket: String,
    key: String,
}

impl S3Uri {
    fn child(&self, key: String) -> Self {
        Self {
            bucket: self.bucket.clone(),
            key,
        }
    }

    /// The key as a directory prefix: `logs` -> `logs/`, so prefix operations
    /// never touch siblings such as `logs-archive/`.
    fn dir_prefix(&self) -> String {
        if self.key.is_empty() || self.key.ends_with('/') {
            self.key.clone()
        } else {
            format!("{}/", self.key)
        }
    }

    /// CopySource must be URL-encoded per path segment while keeping `/` separators.
    fn copy_source(&self) -> String {
        let encoded_key = self
            .key
            .split('/')
            .map(|segment| urlencoding::encode(segment).into_owned())
            .collect::<Vec<_>>()
            .join("/");
        format!("{}/{encoded_key}", self.bucket)
    }
}

impl std::fmt::Display for S3Uri {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "s3://{}/{}", self.bucket, self.key)
    }
}

#[derive(Debug, Clone)]
enum Location {
    S3(S3Uri),
    Local(PathBuf),
}

#[derive(Debug, Serialize)]
struct BucketRow {
    bucket: String,
}

#[derive(Debug, Serialize)]
struct ObjectRow {
    bucket: String,
    key: String,
    size: i64,
    last_modified: Option<String>,
    etag: Option<String>,
}

#[derive(Debug, Serialize)]
struct PrefixRow {
    bucket: String,
    prefix: String,
}

#[derive(Debug, Serialize)]
struct ActionRow {
    action: &'static str,
    source: Option<String>,
    destination: Option<String>,
    bytes: Option<u64>,
    dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

pub async fn run(globals: &Globals, command: &S3Command) -> Result<()> {
    match &command.command {
        S3Subcommand::Ls(args) => ls(globals, args).await,
        S3Subcommand::Get(args) => get(globals, args).await,
        S3Subcommand::Put(args) => put(globals, args).await,
        S3Subcommand::Sync(args) => sync(globals, args).await,
        S3Subcommand::Rm(args) => rm(globals, args).await,
        S3Subcommand::Cp(args) => cp(globals, args, "cp").await,
        S3Subcommand::Mv(args) => cp(globals, args, "mv").await,
        S3Subcommand::Presign(args) => presign(globals, args).await,
        S3Subcommand::Du(args) => du(globals, args).await,
        S3Subcommand::Head(args) => head(globals, args).await,
    }
}

/// A client signed for `bucket`'s own region. S3 answers requests sent to the
/// wrong region with a PermanentRedirect instead of following it, so look the
/// region up first the way the AWS CLI does.
async fn bucket_client(context: &AwsContext, path_style: bool, bucket: &str) -> aws_sdk_s3::Client {
    let client = context.s3(path_style, None);
    // Custom endpoints (minio, localstack, AWS_ENDPOINT_URL_S3) have no regional redirects.
    if context.service_endpoint_url("S3").is_some() {
        return client;
    }
    // HeadBucket reports the region on success and on 301/403 errors. Anything
    // else falls through so the real request surfaces the real error.
    let region = match client.head_bucket().bucket(bucket).send().await {
        Ok(output) => output.bucket_region().map(str::to_owned),
        Err(error) => error
            .raw_response()
            .and_then(|response| response.headers().get("x-amz-bucket-region"))
            .map(str::to_owned),
    };
    match region {
        Some(region) if context.region() != Some(region.as_str()) => {
            context.s3(path_style, Some(Region::new(region)))
        }
        _ => client,
    }
}

async fn location_client(
    context: &AwsContext,
    path_style: bool,
    location: &Location,
) -> aws_sdk_s3::Client {
    match location {
        Location::S3(uri) => bucket_client(context, path_style, &uri.bucket).await,
        Location::Local(_) => context.s3(path_style, None),
    }
}

async fn ls(globals: &Globals, args: &S3LsArgs) -> Result<()> {
    let context = AwsContext::new(globals).await?;
    let Some(uri) = &args.uri else {
        let client = context.s3(args.common.path_style, None);
        let mut emitter = StreamEmitter::new(globals);
        let mut pages = client.list_buckets().into_paginator().send();
        while let Some(page) = pages.next().await {
            let page = page.map_err(AwlError::sdk)?;
            let rows = page
                .buckets()
                .iter()
                .filter_map(|bucket| {
                    bucket.name().map(|name| BucketRow {
                        bucket: name.to_owned(),
                    })
                })
                .collect::<Vec<_>>();
            emitter.push_many(rows)?;
        }
        return emitter.finish();
    };

    let uri = parse_s3_uri(uri)?;
    let client = bucket_client(&context, args.common.path_style, &uri.bucket).await;
    let mut request = client
        .list_objects_v2()
        .bucket(&uri.bucket)
        .prefix(&uri.key);
    if !args.recursive {
        request = request.delimiter("/");
    }
    let mut emitter = StreamEmitter::new(globals);
    let mut pages = request.into_paginator().send();
    while let Some(page) = pages.next().await {
        let page = page.map_err(AwlError::sdk)?;
        let mut rows = Vec::with_capacity(page.common_prefixes().len() + page.contents().len());
        for prefix in page.common_prefixes() {
            if let Some(prefix) = prefix.prefix() {
                rows.push(serde_json::to_value(PrefixRow {
                    bucket: uri.bucket.clone(),
                    prefix: prefix.to_owned(),
                })?);
            }
        }
        for object in page.contents() {
            rows.push(serde_json::to_value(ObjectRow {
                bucket: uri.bucket.clone(),
                key: object.key().unwrap_or_default().to_owned(),
                size: object.size().unwrap_or_default(),
                last_modified: object.last_modified().map(ToString::to_string),
                etag: object.e_tag().map(str::to_owned),
            })?);
        }
        emitter.push_batch(rows)?;
    }
    emitter.finish()
}

async fn get(globals: &Globals, args: &S3GetArgs) -> Result<()> {
    let uri = parse_s3_object_uri(&args.uri)?;
    let context = AwsContext::new(globals).await?;
    let client = bucket_client(&context, args.common.path_style, &uri.bucket).await;

    if args
        .dest
        .as_deref()
        .is_some_and(|dest| dest.as_os_str() == "-")
    {
        let mut body = client
            .get_object()
            .bucket(&uri.bucket)
            .key(&uri.key)
            .send()
            .await
            .map_err(AwlError::sdk)?
            .body;
        let mut stdout = tokio::io::stdout();
        while let Some(chunk) = body.try_next().await.map_err(AwlError::aws)? {
            stdout
                .write_all(&chunk)
                .await
                .map_err(AwlError::stdout_io)?;
        }
        stdout.flush().await.map_err(AwlError::stdout_io)?;
        return Ok(());
    }

    let dest = match &args.dest {
        Some(dest) => dest.clone(),
        None => PathBuf::from(crate::cli::filename(Path::new(&uri.key)).ok_or_else(|| {
            AwlError::Usage {
                message: "cannot infer destination filename from S3 key".to_owned(),
            }
        })?),
    };
    let bytes = download(&client, &uri, &dest).await?;
    output::ack(
        globals,
        Output::one(ActionRow {
            action: "get",
            source: Some(uri.to_string()),
            destination: Some(dest.display().to_string()),
            bytes: Some(bytes),
            dry_run: false,
            error: None,
        })?,
    )
}

async fn put(globals: &Globals, args: &S3PutArgs) -> Result<()> {
    let uri = parse_s3_object_uri(&args.uri)?;
    let part_size = checked_part_size(args.transfer.part_size)?;
    let context = AwsContext::new(globals).await?;
    let client = bucket_client(&context, args.common.path_style, &uri.bucket).await;
    let options = PutOptions {
        content_type: args.content_type.clone(),
        metadata: args.metadata.iter().cloned().collect(),
        acl: args.acl.clone(),
        storage_class: args.storage_class.clone(),
    };
    let size = upload(&client, &args.src, &uri, part_size, &options).await?;
    output::ack(
        globals,
        Output::one(ActionRow {
            action: "put",
            source: Some(args.src.display().to_string()),
            destination: Some(uri.to_string()),
            bytes: Some(size),
            dry_run: false,
            error: None,
        })?,
    )
}

async fn rm(globals: &Globals, args: &S3RmArgs) -> Result<()> {
    let uri = parse_s3_uri(&args.uri)?;
    if !args.recursive && uri.key.is_empty() {
        return Err(AwlError::Usage {
            message: "s3 rm needs an object key, or -r to remove a prefix".to_owned(),
        });
    }
    let context = AwsContext::new(globals).await?;
    let client = bucket_client(&context, args.common.path_style, &uri.bucket).await;
    let dry_run = args.dry_run.dry_run;
    let mut emitter = StreamEmitter::new_ack(globals);

    if !args.recursive {
        let keys = vec![uri.key.clone()];
        if !dry_run {
            delete_keys(&client, &uri.bucket, &keys).await?;
        }
        emitter.push_many(rm_rows(&uri, keys, dry_run))?;
        return emitter.finish();
    }

    let prefix = uri.dir_prefix();
    let mut pages = client
        .list_objects_v2()
        .bucket(&uri.bucket)
        .prefix(&prefix)
        .into_paginator()
        .send();
    let mut batch = Vec::with_capacity(DELETE_BATCH);
    while let Some(page) = pages.next().await {
        let page = page.map_err(AwlError::sdk)?;
        for object in page.contents() {
            if let Some(key) = object.key() {
                batch.push(key.to_owned());
                if batch.len() >= DELETE_BATCH {
                    flush_rm_batch(&client, &uri, &mut batch, dry_run, &mut emitter).await?;
                }
            }
        }
    }
    if !batch.is_empty() {
        flush_rm_batch(&client, &uri, &mut batch, dry_run, &mut emitter).await?;
    }
    emitter.finish()
}

async fn flush_rm_batch(
    client: &aws_sdk_s3::Client,
    uri: &S3Uri,
    batch: &mut Vec<String>,
    dry_run: bool,
    emitter: &mut StreamEmitter<'_>,
) -> Result<()> {
    let keys = std::mem::take(batch);
    if !dry_run {
        delete_keys(client, &uri.bucket, &keys).await?;
    }
    emitter.push_many(rm_rows(uri, keys, dry_run))
}

fn rm_rows(uri: &S3Uri, keys: Vec<String>, dry_run: bool) -> Vec<ActionRow> {
    keys.into_iter()
        .map(|key| ActionRow {
            action: "rm",
            source: Some(uri.child(key).to_string()),
            destination: None,
            bytes: None,
            dry_run,
            error: None,
        })
        .collect()
}

async fn cp(globals: &Globals, args: &S3CpArgs, action: &'static str) -> Result<()> {
    let src = parse_s3_object_uri(&args.src)?;
    let dst = parse_s3_object_uri(&args.dst)?;
    if src == dst {
        return Err(AwlError::Usage {
            message: format!("source and destination are the same: {src}"),
        });
    }
    let part_size = checked_part_size(args.transfer.part_size)?;
    let context = AwsContext::new(globals).await?;
    let src_client = bucket_client(&context, args.common.path_style, &src.bucket).await;
    let dst_client = if dst.bucket == src.bucket {
        src_client.clone()
    } else {
        bucket_client(&context, args.common.path_style, &dst.bucket).await
    };
    let head = src_client
        .head_object()
        .bucket(&src.bucket)
        .key(&src.key)
        .send()
        .await
        .map_err(AwlError::sdk)?;
    let size = head.content_length().unwrap_or_default().max(0) as u64;
    copy(
        &src_client,
        &dst_client,
        &src,
        &dst,
        size,
        part_size,
        Some(&head),
    )
    .await?;
    if action == "mv" {
        delete_keys(&src_client, &src.bucket, std::slice::from_ref(&src.key)).await?;
    }
    output::ack(
        globals,
        Output::one(ActionRow {
            action,
            source: Some(src.to_string()),
            destination: Some(dst.to_string()),
            bytes: Some(size),
            dry_run: false,
            error: None,
        })?,
    )
}

async fn presign(globals: &Globals, args: &S3PresignArgs) -> Result<()> {
    let uri = parse_s3_object_uri(&args.uri)?;
    let context = AwsContext::new(globals).await?;
    let client = bucket_client(&context, args.common.path_style, &uri.bucket).await;
    let config = PresigningConfig::expires_in(args.expires).map_err(|error| AwlError::Usage {
        message: error.to_string(),
    })?;
    let presigned = match args.method {
        PresignMethod::Get => client
            .get_object()
            .bucket(&uri.bucket)
            .key(&uri.key)
            .presigned(config)
            .await
            .map_err(AwlError::sdk)?,
        PresignMethod::Put => client
            .put_object()
            .bucket(&uri.bucket)
            .key(&uri.key)
            .presigned(config)
            .await
            .map_err(AwlError::sdk)?,
    };
    output::emit(
        globals,
        Output::one(serde_json::json!({
            "url": presigned.uri().to_string(),
            "method": args.method.as_str(),
        }))?,
    )
}

async fn du(globals: &Globals, args: &S3UriArgs) -> Result<()> {
    let uri = parse_s3_uri(&args.uri)?;
    let context = AwsContext::new(globals).await?;
    let client = bucket_client(&context, args.common.path_style, &uri.bucket).await;
    let prefix = uri.dir_prefix();
    let mut objects = 0u64;
    let mut bytes = 0u64;
    let mut pages = client
        .list_objects_v2()
        .bucket(&uri.bucket)
        .prefix(&prefix)
        .into_paginator()
        .send();
    while let Some(page) = pages.next().await {
        let page = page.map_err(AwlError::sdk)?;
        for object in page.contents() {
            if object.key().is_some() {
                objects += 1;
                bytes += object.size().unwrap_or_default().max(0) as u64;
            }
        }
    }
    output::emit(
        globals,
        Output::one(serde_json::json!({
            "bucket": uri.bucket,
            "prefix": prefix,
            "objects": objects,
            "bytes": bytes,
        }))?,
    )
}

async fn head(globals: &Globals, args: &S3UriArgs) -> Result<()> {
    let uri = parse_s3_object_uri(&args.uri)?;
    let context = AwsContext::new(globals).await?;
    let client = bucket_client(&context, args.common.path_style, &uri.bucket).await;
    let response = client
        .head_object()
        .bucket(&uri.bucket)
        .key(&uri.key)
        .send()
        .await
        .map_err(AwlError::sdk)?;
    output::emit(
        globals,
        Output::one(serde_json::json!({
            "bucket": uri.bucket,
            "key": uri.key,
            "content_length": response.content_length(),
            "content_type": response.content_type(),
            "last_modified": response.last_modified().map(ToString::to_string),
            "etag": response.e_tag(),
            "metadata": response.metadata(),
        }))?,
    )
}

// sync

/// Size and modification time (whole seconds since the epoch) of one entry,
/// keyed by its `/`-separated path relative to the sync root.
#[derive(Debug, Clone, Copy)]
struct Entry {
    size: u64,
    modified: i64,
}

#[derive(Debug)]
enum Transfer {
    Upload { path: PathBuf, dst: S3Uri },
    Download { src: S3Uri, path: PathBuf },
    Copy { src: S3Uri, dst: S3Uri },
}

async fn sync(globals: &Globals, args: &S3SyncArgs) -> Result<()> {
    let src = parse_location(&args.src)?;
    let dst = parse_location(&args.dst)?;
    if let (Location::Local(_), Location::Local(_)) = (&src, &dst) {
        return Err(AwlError::Usage {
            message: "s3 sync requires at least one s3:// location".to_owned(),
        });
    }
    let filter = PathFilter::new(&args.include, &args.exclude)?;
    let part_size = checked_part_size(args.transfer.part_size)?;
    let dry_run = args.dry_run.dry_run;

    // A missing source would look empty and turn --delete into a wipe.
    if let Location::Local(root) = &src
        && !root.is_dir()
    {
        return Err(AwlError::Usage {
            message: format!("sync source {} is not a directory", root.display()),
        });
    }

    let context = AwsContext::new(globals).await?;
    let src_client = location_client(&context, args.common.path_style, &src).await;
    let dst_client = match (&src, &dst) {
        (Location::S3(s), Location::S3(d)) if s.bucket == d.bucket => src_client.clone(),
        _ => location_client(&context, args.common.path_style, &dst).await,
    };

    let (source, destination) = tokio::try_join!(
        list_location(&src_client, &src),
        list_location(&dst_client, &dst),
    )?;

    let mut transfers = Vec::new();
    for (relative, entry) in &source {
        if !filter.matches(relative) {
            continue;
        }
        let unchanged = destination.get(relative).is_some_and(|existing| {
            existing.size == entry.size && existing.modified >= entry.modified
        });
        if !unchanged {
            transfers.push((transfer_for(&src, &dst, relative)?, entry.size));
        }
    }
    let deletes = if args.delete {
        destination
            .keys()
            .filter(|relative| !source.contains_key(*relative) && filter.matches(relative))
            .cloned()
            .collect::<Vec<_>>()
    } else {
        Vec::new()
    };

    let (mut rows, failed) = if dry_run {
        (
            transfers
                .iter()
                .map(|(transfer, size)| transfer_row(transfer, *size, true, None))
                .collect::<Vec<_>>(),
            0usize,
        )
    } else {
        execute_transfers(
            transfers,
            usize::from(args.concurrency),
            args.fail_fast,
            |(transfer, size)| {
                let (src_client, dst_client) = (&src_client, &dst_client);
                async move {
                    let result =
                        run_transfer(src_client, dst_client, &transfer, size, part_size).await;
                    let (actual_size, error) = match result {
                        Ok(bytes) => (bytes, None),
                        Err(error) => (size, Some(error.to_string())),
                    };
                    transfer_row(&transfer, actual_size, false, error)
                }
            },
        )
        .await
    };

    // A failed or interrupted transfer pass means the source view is not fully
    // mirrored, so deleting would remove data that was never replaced.
    if failed == 0 {
        rows.extend(delete_relative(&dst_client, &dst, &deletes, dry_run).await?);
    }

    output::ack(globals, Output::many(rows)?)?;
    if failed > 0 {
        return Err(AwlError::Aws {
            message: format!(
                "{failed} transfer(s) failed{}",
                if args.delete { "; skipped deletes" } else { "" }
            ),
        });
    }
    Ok(())
}

/// Run up to `concurrency` transfers at once. With `fail_fast`, stop starting
/// queued transfers after the first failure while letting in-flight transfers
/// drain so multipart aborts and `.awl-partial` removals always execute.
async fn execute_transfers<T, F, Fut>(
    transfers: Vec<T>,
    concurrency: usize,
    fail_fast: bool,
    mut make_future: F,
) -> (Vec<ActionRow>, usize)
where
    F: FnMut(T) -> Fut,
    Fut: std::future::Future<Output = ActionRow>,
{
    let concurrency = concurrency.max(1);
    let mut pending = transfers.into_iter();
    let mut in_flight = FuturesUnordered::new();
    let mut rows = Vec::new();
    let mut failed = 0usize;
    let mut stop_spawning = false;

    loop {
        while !stop_spawning && in_flight.len() < concurrency {
            let Some(item) = pending.next() else {
                break;
            };
            in_flight.push(make_future(item));
        }
        let Some(row) = in_flight.next().await else {
            break;
        };
        if let Some(error) = &row.error {
            failed += 1;
            eprintln!(
                "{} {} failed: {error}",
                row.action,
                row.source.as_deref().unwrap_or_default()
            );
            if fail_fast {
                stop_spawning = true;
            }
        }
        rows.push(row);
    }

    (rows, failed)
}

fn transfer_for(src: &Location, dst: &Location, relative: &str) -> Result<Transfer> {
    Ok(match (src, dst) {
        (Location::Local(root), Location::S3(dst)) => Transfer::Upload {
            path: local_path(root, relative)?,
            dst: dst.child(format!("{}{relative}", dst.dir_prefix())),
        },
        (Location::S3(src), Location::Local(root)) => Transfer::Download {
            src: src.child(format!("{}{relative}", src.dir_prefix())),
            path: local_path(root, relative)?,
        },
        (Location::S3(src), Location::S3(dst)) => Transfer::Copy {
            src: src.child(format!("{}{relative}", src.dir_prefix())),
            dst: dst.child(format!("{}{relative}", dst.dir_prefix())),
        },
        (Location::Local(_), Location::Local(_)) => {
            return Err(AwlError::Usage {
                message: "s3 sync requires at least one s3:// location".to_owned(),
            });
        }
    })
}

async fn run_transfer(
    src_client: &aws_sdk_s3::Client,
    dst_client: &aws_sdk_s3::Client,
    transfer: &Transfer,
    size: u64,
    part_size: u64,
) -> Result<u64> {
    match transfer {
        Transfer::Upload { path, dst } => {
            upload(dst_client, path, dst, part_size, &PutOptions::default()).await
        }
        Transfer::Download { src, path } => download(src_client, src, path).await,
        Transfer::Copy { src, dst } => {
            copy(src_client, dst_client, src, dst, size, part_size, None).await?;
            Ok(size)
        }
    }
}

fn transfer_row(transfer: &Transfer, size: u64, dry_run: bool, error: Option<String>) -> ActionRow {
    let (action, source, destination) = match transfer {
        Transfer::Upload { path, dst } => ("upload", path.display().to_string(), dst.to_string()),
        Transfer::Download { src, path } => {
            ("download", src.to_string(), path.display().to_string())
        }
        Transfer::Copy { src, dst } => ("copy", src.to_string(), dst.to_string()),
    };
    ActionRow {
        action,
        source: Some(source),
        destination: Some(destination),
        bytes: Some(size),
        dry_run,
        error,
    }
}

async fn delete_relative(
    client: &aws_sdk_s3::Client,
    location: &Location,
    relatives: &[String],
    dry_run: bool,
) -> Result<Vec<ActionRow>> {
    let targets = match location {
        Location::S3(uri) => relatives
            .iter()
            .map(|relative| format!("{}{relative}", uri.dir_prefix()))
            .collect::<Vec<_>>(),
        Location::Local(root) => relatives
            .iter()
            .map(|relative| Ok(local_path(root, relative)?.display().to_string()))
            .collect::<Result<Vec<_>>>()?,
    };
    if !dry_run {
        match location {
            Location::S3(uri) => delete_keys(client, &uri.bucket, &targets).await?,
            Location::Local(_) => {
                for path in &targets {
                    tokio::fs::remove_file(path).await?;
                }
            }
        }
    }
    Ok(targets
        .into_iter()
        .map(|target| ActionRow {
            action: "delete",
            source: None,
            destination: Some(match location {
                Location::S3(uri) => uri.child(target).to_string(),
                Location::Local(_) => target,
            }),
            bytes: None,
            dry_run,
            error: None,
        })
        .collect())
}

async fn list_location(
    client: &aws_sdk_s3::Client,
    location: &Location,
) -> Result<BTreeMap<String, Entry>> {
    match location {
        Location::S3(uri) => {
            let prefix = uri.dir_prefix();
            Ok(list_objects(client, &uri.bucket, &prefix)
                .await?
                .into_iter()
                .filter_map(|(key, entry)| {
                    // Zero-byte `dir/` markers are not files on either side.
                    key.strip_prefix(&prefix)
                        .filter(|relative| !relative.is_empty() && !relative.ends_with('/'))
                        .map(|relative| (relative.to_owned(), entry))
                })
                .collect())
        }
        Location::Local(root) => {
            let root = root.clone();
            tokio::task::spawn_blocking(move || list_local(&root))
                .await
                .map_err(|error| AwlError::Io(std::io::Error::other(error)))?
        }
    }
}

fn list_local(root: &Path) -> Result<BTreeMap<String, Entry>> {
    let mut out = BTreeMap::new();
    if !root.exists() {
        return Ok(out);
    }
    for entry in WalkDir::new(root) {
        let entry = entry.map_err(|error| AwlError::Io(std::io::Error::other(error)))?;
        if !entry.file_type().is_file() {
            continue;
        }
        let relative = entry
            .path()
            .strip_prefix(root)
            .map_err(|error| AwlError::Usage {
                message: error.to_string(),
            })?;
        let metadata = entry
            .metadata()
            .map_err(|error| AwlError::Io(std::io::Error::other(error)))?;
        let modified = metadata
            .modified()?
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs() as i64)
            .unwrap_or_default();
        out.insert(
            path_to_key(relative)?,
            Entry {
                size: metadata.len(),
                modified,
            },
        );
    }
    Ok(out)
}

/// Every object under `prefix`, keyed by full key.
async fn list_objects(
    client: &aws_sdk_s3::Client,
    bucket: &str,
    prefix: &str,
) -> Result<BTreeMap<String, Entry>> {
    let mut out = BTreeMap::new();
    let mut pages = client
        .list_objects_v2()
        .bucket(bucket)
        .prefix(prefix)
        .into_paginator()
        .send();
    while let Some(page) = pages.next().await {
        let page = page.map_err(AwlError::sdk)?;
        for object in page.contents() {
            if let Some(key) = object.key() {
                out.insert(
                    key.to_owned(),
                    Entry {
                        size: object.size().unwrap_or_default().max(0) as u64,
                        modified: object
                            .last_modified()
                            .map(|time| time.secs())
                            .unwrap_or_default(),
                    },
                );
            }
        }
    }
    Ok(out)
}

async fn delete_keys(client: &aws_sdk_s3::Client, bucket: &str, keys: &[String]) -> Result<()> {
    for batch in keys.chunks(DELETE_BATCH) {
        let objects = batch
            .iter()
            .map(|key| {
                ObjectIdentifier::builder()
                    .key(key)
                    .build()
                    .map_err(AwlError::aws)
            })
            .collect::<Result<Vec<_>>>()?;
        let delete = Delete::builder()
            .set_objects(Some(objects))
            .quiet(true)
            .build()
            .map_err(AwlError::aws)?;
        let response = client
            .delete_objects()
            .bucket(bucket)
            .delete(delete)
            .send()
            .await
            .map_err(AwlError::sdk)?;
        if let Some(error) = response.errors().first() {
            return Err(AwlError::Aws {
                message: format!(
                    "delete s3://{bucket}/{} failed: {}: {} ({} of {} failed)",
                    error.key().unwrap_or_default(),
                    error.code().unwrap_or_default(),
                    error.message().unwrap_or_default(),
                    response.errors().len(),
                    batch.len()
                ),
            });
        }
    }
    Ok(())
}

// transfers

#[derive(Debug, Default)]
struct PutOptions {
    content_type: Option<String>,
    metadata: HashMap<String, String>,
    acl: Option<String>,
    storage_class: Option<String>,
}

fn checked_part_size(part_size: u64) -> Result<u64> {
    if part_size < MIN_PART_SIZE {
        return Err(AwlError::Usage {
            message: format!("--part-size must be at least {MIN_PART_SIZE} bytes (5 MiB)"),
        });
    }
    if part_size > MAX_PART_SIZE {
        return Err(AwlError::Usage {
            message: format!("--part-size must be at most {MAX_PART_SIZE} bytes (5 GiB)"),
        });
    }
    Ok(part_size)
}

/// Grow the part size when needed to stay under S3's 10,000 part limit.
fn effective_part_size(size: u64, part_size: u64) -> Result<u64> {
    let effective = part_size.max(size.div_ceil(MAX_PARTS));
    if effective > MAX_PART_SIZE {
        return Err(AwlError::Usage {
            message: format!(
                "object size {size} bytes exceeds S3's maximum 5 TiB multipart upload limit"
            ),
        });
    }
    Ok(effective)
}

async fn upload(
    client: &aws_sdk_s3::Client,
    path: &Path,
    dst: &S3Uri,
    part_size: u64,
    options: &PutOptions,
) -> Result<u64> {
    // Re-stat right before transferring so files that grew since sync listing are not truncated.
    let size = tokio::fs::metadata(path).await?.len();
    if size <= part_size {
        let body = ByteStream::from_path(path).await.map_err(AwlError::aws)?;
        client
            .put_object()
            .bucket(&dst.bucket)
            .key(&dst.key)
            .body(body)
            .set_content_type(options.content_type.clone())
            .set_metadata((!options.metadata.is_empty()).then(|| options.metadata.clone()))
            .set_acl(options.acl.as_deref().map(Into::into))
            .set_storage_class(options.storage_class.as_deref().map(Into::into))
            .send()
            .await
            .map_err(AwlError::sdk)?;
        return Ok(size);
    }

    let part_size = effective_part_size(size, part_size)?;
    let created = client
        .create_multipart_upload()
        .bucket(&dst.bucket)
        .key(&dst.key)
        .set_content_type(options.content_type.clone())
        .set_metadata((!options.metadata.is_empty()).then(|| options.metadata.clone()))
        .set_acl(options.acl.as_deref().map(Into::into))
        .set_storage_class(options.storage_class.as_deref().map(Into::into))
        .send()
        .await
        .map_err(AwlError::sdk)?;
    let upload_id = created
        .upload_id()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| AwlError::Aws {
            message: format!("create_multipart_upload for {dst} returned no upload_id"),
        })?
        .to_owned();

    let mut ranges = Vec::new();
    let mut offset = 0u64;
    let mut number = 1i32;
    while offset < size {
        let length = part_size.min(size - offset);
        ranges.push((number, offset, length));
        offset += length;
        number += 1;
    }

    let result = async {
        let parts = run_multipart_parts(ranges, |(number, offset, length)| {
            let upload_id = upload_id.as_str();
            async move {
                let body = ByteStream::read_from()
                    .path(path)
                    .offset(offset)
                    .length(Length::Exact(length))
                    .build()
                    .await
                    .map_err(AwlError::aws)?;
                let part = client
                    .upload_part()
                    .bucket(&dst.bucket)
                    .key(&dst.key)
                    .upload_id(upload_id)
                    .part_number(number)
                    .body(body)
                    .send()
                    .await
                    .map_err(AwlError::sdk)?;
                Ok(CompletedPart::builder()
                    .part_number(number)
                    .set_e_tag(part.e_tag().map(str::to_owned))
                    .build())
            }
        })
        .await?;
        complete_multipart(client, dst, &upload_id, parts).await
    }
    .await;
    abort_on_error(client, dst, &upload_id, result).await?;
    Ok(size)
}

/// Copy `src` to `dst`. Requests go to the destination bucket's region;
/// `src_client` is only used to read source metadata for multipart copies.
async fn copy(
    src_client: &aws_sdk_s3::Client,
    client: &aws_sdk_s3::Client,
    src: &S3Uri,
    dst: &S3Uri,
    size: u64,
    part_size: u64,
    head: Option<&aws_sdk_s3::operation::head_object::HeadObjectOutput>,
) -> Result<()> {
    if size <= MAX_PART_SIZE {
        client
            .copy_object()
            .bucket(&dst.bucket)
            .key(&dst.key)
            .copy_source(src.copy_source())
            .send()
            .await
            .map_err(AwlError::sdk)?;
        return Ok(());
    }

    let part_size = effective_part_size(size, part_size)?;
    // Multipart copies do not carry metadata over on their own.
    let head = match head {
        Some(head) => head.clone(),
        None => src_client
            .head_object()
            .bucket(&src.bucket)
            .key(&src.key)
            .send()
            .await
            .map_err(AwlError::sdk)?,
    };
    let created = client
        .create_multipart_upload()
        .bucket(&dst.bucket)
        .key(&dst.key)
        .set_content_type(head.content_type().map(str::to_owned))
        .set_content_encoding(head.content_encoding().map(str::to_owned))
        .set_content_disposition(head.content_disposition().map(str::to_owned))
        .set_content_language(head.content_language().map(str::to_owned))
        .set_cache_control(head.cache_control().map(str::to_owned))
        .set_metadata(head.metadata().cloned())
        .send()
        .await
        .map_err(AwlError::sdk)?;
    let upload_id = created
        .upload_id()
        .filter(|id| !id.is_empty())
        .ok_or_else(|| AwlError::Aws {
            message: format!("create_multipart_upload for {dst} returned no upload_id"),
        })?
        .to_owned();

    let mut ranges = Vec::new();
    let mut offset = 0u64;
    let mut number = 1i32;
    while offset < size {
        let end = offset.saturating_add(part_size).min(size) - 1;
        ranges.push((number, offset, end));
        offset = end + 1;
        number += 1;
    }

    let copy_source = src.copy_source();
    let result = async {
        let parts = run_multipart_parts(ranges, |(number, offset, end)| {
            let upload_id = upload_id.as_str();
            let copy_source = copy_source.as_str();
            async move {
                let part = client
                    .upload_part_copy()
                    .bucket(&dst.bucket)
                    .key(&dst.key)
                    .upload_id(upload_id)
                    .part_number(number)
                    .copy_source(copy_source)
                    .copy_source_range(format!("bytes={offset}-{end}"))
                    .send()
                    .await
                    .map_err(AwlError::sdk)?;
                Ok(CompletedPart::builder()
                    .part_number(number)
                    .set_e_tag(
                        part.copy_part_result()
                            .and_then(|result| result.e_tag())
                            .map(str::to_owned),
                    )
                    .build())
            }
        })
        .await?;
        complete_multipart(client, dst, &upload_id, parts).await
    }
    .await;
    abort_on_error(client, dst, &upload_id, result).await
}

/// Run multipart part futures concurrently, draining in-flight parts on error
/// before returning so `abort_on_error` never races with active part uploads,
/// and return completed parts sorted by `part_number` as S3 requires.
async fn run_multipart_parts<T, F, Fut>(
    items: Vec<T>,
    mut make_future: F,
) -> Result<Vec<CompletedPart>>
where
    F: FnMut(T) -> Fut,
    Fut: std::future::Future<Output = Result<CompletedPart>>,
{
    let mut pending = items.into_iter();
    let mut in_flight = FuturesUnordered::new();
    let mut parts = Vec::new();
    let mut first_error: Option<AwlError> = None;

    loop {
        while first_error.is_none() && in_flight.len() < PART_CONCURRENCY {
            let Some(item) = pending.next() else {
                break;
            };
            in_flight.push(make_future(item));
        }
        let Some(result) = in_flight.next().await else {
            break;
        };
        match result {
            Ok(part) => parts.push(part),
            Err(error) => {
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
        }
    }

    if let Some(error) = first_error {
        return Err(error);
    }
    parts.sort_by_key(|part| part.part_number().unwrap_or_default());
    Ok(parts)
}

async fn complete_multipart(
    client: &aws_sdk_s3::Client,
    dst: &S3Uri,
    upload_id: &str,
    parts: Vec<CompletedPart>,
) -> Result<()> {
    client
        .complete_multipart_upload()
        .bucket(&dst.bucket)
        .key(&dst.key)
        .upload_id(upload_id)
        .multipart_upload(
            CompletedMultipartUpload::builder()
                .set_parts(Some(parts))
                .build(),
        )
        .send()
        .await
        .map_err(AwlError::sdk)?;
    Ok(())
}

async fn abort_on_error(
    client: &aws_sdk_s3::Client,
    dst: &S3Uri,
    upload_id: &str,
    result: Result<()>,
) -> Result<()> {
    if result.is_err() {
        // Best effort: an abandoned upload only costs storage until a lifecycle rule clears it.
        let _ = client
            .abort_multipart_upload()
            .bucket(&dst.bucket)
            .key(&dst.key)
            .upload_id(upload_id)
            .send()
            .await;
    }
    result
}

/// Stream an object to `path` through a unique temporary sibling file, so a
/// failed download never leaves a truncated file in place.
async fn download(client: &aws_sdk_s3::Client, src: &S3Uri, path: &Path) -> Result<u64> {
    let response = client
        .get_object()
        .bucket(&src.bucket)
        .key(&src.key)
        .send()
        .await
        .map_err(AwlError::sdk)?;
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        tokio::fs::create_dir_all(parent).await?;
    }
    let temp = temp_download_path(path)?;
    let result = async {
        let mut file = tokio::fs::File::create(&temp).await?;
        let mut body = response.body;
        let mut bytes = 0u64;
        while let Some(chunk) = body.try_next().await.map_err(AwlError::aws)? {
            file.write_all(&chunk).await?;
            bytes += chunk.len() as u64;
        }
        file.flush().await?;
        // Close the handle before renaming so Windows does not reject the rename.
        drop(file);
        tokio::fs::rename(&temp, path).await?;
        Ok(bytes)
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&temp).await;
    }
    result
}

fn temp_download_path(path: &Path) -> Result<PathBuf> {
    let file_name = crate::cli::filename(path).ok_or_else(|| AwlError::Usage {
        message: format!("invalid destination path {}", path.display()),
    })?;
    let suffix = format!(
        ".{}-{}.awl-partial",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    // Keep the temp filename well under the 255-byte filesystem component limit.
    let raw = file_name.to_string_lossy();
    let max_prefix = 240usize.saturating_sub(suffix.len());
    let mut prefix = raw.as_ref();
    while prefix.len() > max_prefix {
        prefix = &prefix[..prefix.floor_char_boundary(max_prefix)];
    }
    Ok(path.with_file_name(format!(".{prefix}{suffix}")))
}

// paths

fn parse_s3_uri(uri: &str) -> Result<S3Uri> {
    let Some(rest) = uri.strip_prefix("s3://") else {
        return Err(AwlError::Usage {
            message: format!("expected s3:// URI, got {uri:?}"),
        });
    };
    let (bucket, key) = rest.split_once('/').unwrap_or((rest, ""));
    if bucket.is_empty() {
        return Err(AwlError::Usage {
            message: "S3 URI is missing bucket".to_owned(),
        });
    }
    Ok(S3Uri {
        bucket: bucket.to_owned(),
        key: key.to_owned(),
    })
}

fn parse_s3_object_uri(uri: &str) -> Result<S3Uri> {
    let parsed = parse_s3_uri(uri)?;
    if parsed.key.is_empty() {
        return Err(AwlError::Usage {
            message: format!("S3 URI {uri:?} is missing an object key"),
        });
    }
    Ok(parsed)
}

fn parse_location(value: &str) -> Result<Location> {
    if value.starts_with("s3://") {
        parse_s3_uri(value).map(Location::S3)
    } else {
        Ok(Location::Local(PathBuf::from(value)))
    }
}

/// Map a relative S3 key under `root`, refusing anything that could escape it
/// (`..`, absolute paths, empty segments, drive prefixes).
fn local_path(root: &Path, relative: &str) -> Result<PathBuf> {
    let mut path = root.to_path_buf();
    for segment in relative.split('/') {
        let mut components = Path::new(segment).components();
        match (components.next(), components.next()) {
            (Some(Component::Normal(part)), None) if part == segment => path.push(part),
            _ => {
                return Err(AwlError::Usage {
                    message: format!("refusing unsafe local path for S3 key {relative:?}"),
                });
            }
        }
    }
    Ok(path)
}

fn path_to_key(path: &Path) -> Result<String> {
    path.components()
        .map(|component| {
            component
                .as_os_str()
                .to_str()
                .ok_or_else(|| AwlError::Usage {
                    message: format!("path is not valid UTF-8: {}", path.display()),
                })
        })
        .collect::<Result<Vec<_>>>()
        .map(|parts| parts.join("/"))
}

struct PathFilter {
    include: Option<GlobSet>,
    exclude: Option<GlobSet>,
}

impl PathFilter {
    fn new(include: &[String], exclude: &[String]) -> Result<Self> {
        Ok(Self {
            include: build_glob_set(include)?,
            exclude: build_glob_set(exclude)?,
        })
    }

    fn matches(&self, path: &str) -> bool {
        let excluded = self.exclude.as_ref().is_some_and(|set| set.is_match(path));
        let included = self.include.as_ref().is_none_or(|set| set.is_match(path));
        included && !excluded
    }
}

fn build_glob_set(patterns: &[String]) -> Result<Option<GlobSet>> {
    if patterns.is_empty() {
        return Ok(None);
    }
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        builder.add(Glob::new(pattern).map_err(|error| AwlError::Usage {
            message: format!("invalid glob {pattern:?}: {error}"),
        })?);
    }
    Ok(Some(builder.build().map_err(|error| AwlError::Usage {
        message: error.to_string(),
    })?))
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{
        ActionRow, MAX_PART_SIZE, MIN_PART_SIZE, checked_part_size, effective_part_size,
        execute_transfers, parse_s3_object_uri, parse_s3_uri, temp_download_path,
    };

    #[test]
    fn dir_prefix_never_matches_siblings() {
        let uri = parse_s3_uri("s3://bucket/logs").expect("valid uri");
        assert_eq!(uri.dir_prefix(), "logs/");
        let root = parse_s3_uri("s3://bucket").expect("valid uri");
        assert_eq!(root.dir_prefix(), "");
    }

    #[test]
    fn parse_s3_object_uri_rejects_missing_key() {
        assert!(parse_s3_object_uri("s3://bucket").is_err());
        assert!(parse_s3_object_uri("s3://bucket/").is_err());
        let ok = parse_s3_object_uri("s3://bucket/a/b.txt").expect("valid object uri");
        assert_eq!(ok.bucket, "bucket");
        assert_eq!(ok.key, "a/b.txt");
    }

    #[test]
    fn copy_source_preserves_slashes_and_encodes_segments() {
        let uri = parse_s3_object_uri("s3://my-bucket/dir/my file+1.txt").expect("valid");
        assert_eq!(uri.copy_source(), "my-bucket/dir/my%20file%2B1.txt");
    }

    #[test]
    fn checked_part_size_enforces_s3_bounds() {
        assert!(checked_part_size(MIN_PART_SIZE - 1).is_err());
        assert!(checked_part_size(MIN_PART_SIZE).is_ok());
        assert!(checked_part_size(MAX_PART_SIZE).is_ok());
        assert!(checked_part_size(MAX_PART_SIZE + 1).is_err());
        assert!(effective_part_size(MAX_PART_SIZE * 10_000 + 1, MIN_PART_SIZE).is_err());
    }

    #[test]
    fn temp_download_path_is_unique_and_bounded() {
        let long_name = "a".repeat(250);
        let target = Path::new("/tmp").join(&long_name);
        let p1 = temp_download_path(&target).expect("p1");
        let p2 = temp_download_path(&target).expect("p2");
        assert_ne!(p1, p2);
        let name_len = p1.file_name().and_then(|n| n.to_str()).expect("utf8").len();
        assert!(name_len <= 255, "temp name too long: {name_len}");
    }

    #[test]
    fn local_path_rejects_escaping_keys() {
        let root = Path::new("out");
        assert_eq!(
            super::local_path(root, "a/b.txt").expect("safe key"),
            Path::new("out/a/b.txt")
        );
        for key in ["/etc/passwd", "../x", "a/../../x", "a//b", "./a"] {
            assert!(
                super::local_path(root, key).is_err(),
                "{key} should be rejected"
            );
        }
    }

    #[tokio::test]
    async fn execute_transfers_fail_fast_drains_inflight_without_spawning_more() {
        let started = Arc::new(AtomicUsize::new(0));
        let cleaned = Arc::new(AtomicUsize::new(0));
        let (rows, failed) = execute_transfers(vec![1usize, 2, 3, 4], 2, true, |id| {
            let started = Arc::clone(&started);
            let cleaned = Arc::clone(&cleaned);
            async move {
                started.fetch_add(1, Ordering::SeqCst);
                if id == 1 {
                    // Simulate an in-flight multipart/download that takes longer than task 2.
                    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                    cleaned.fetch_add(1, Ordering::SeqCst);
                    ActionRow {
                        action: "upload",
                        source: Some(format!("f{id}")),
                        destination: None,
                        bytes: Some(1),
                        dry_run: false,
                        error: None,
                    }
                } else {
                    ActionRow {
                        action: "upload",
                        source: Some(format!("f{id}")),
                        destination: None,
                        bytes: Some(1),
                        dry_run: false,
                        error: Some("boom".to_owned()),
                    }
                }
            }
        })
        .await;

        // Task 1 and task 2 started; task 2 failed; task 1 drained to completion; tasks 3 & 4 never started.
        assert_eq!(started.load(Ordering::SeqCst), 2);
        assert_eq!(cleaned.load(Ordering::SeqCst), 1);
        assert_eq!(failed, 1);
        assert_eq!(rows.len(), 2);
    }
}
