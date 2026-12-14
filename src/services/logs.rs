use std::collections::HashMap;
use std::time::Duration;

use crate::cli::{Globals, LogsCommand, LogsGetArgs, LogsSubcommand, TailOptions};
use crate::client::AwsContext;
use crate::error::{AwlError, Result};
use crate::output::{self, Output, StreamEmitter};

const FOLLOW_POLL: Duration = Duration::from_secs(2);
/// Lookback window in `--follow` mode so late-ingested events from slower log
/// streams are still picked up without re-emitting already printed events.
const FOLLOW_LOOKBACK_MS: i64 = 10_000;

pub async fn run(globals: &Globals, command: &LogsCommand) -> Result<()> {
    let context = AwsContext::new(globals).await?;
    let client = context.logs();
    match &command.command {
        LogsSubcommand::Ls(args) => {
            let mut rows = Vec::new();
            let mut pages = client
                .describe_log_groups()
                .set_log_group_name_prefix(args.prefix.clone())
                .into_paginator()
                .send();
            while let Some(page) = pages.next().await {
                rows.extend(
                    page.map_err(AwlError::sdk)?
                        .log_groups()
                        .iter()
                        .map(|group| {
                            serde_json::json!({
                                "log_group_name": group.log_group_name(),
                                "stored_bytes": group.stored_bytes(),
                                "retention_days": group.retention_in_days(),
                            })
                        }),
                );
            }
            output::emit(globals, Output::Many(rows))
        }
        LogsSubcommand::Streams(args) => {
            let limit = args.limit.unwrap_or(usize::MAX);
            let mut rows = Vec::new();
            let mut pages = client
                .describe_log_streams()
                .log_group_name(&args.group)
                .order_by(aws_sdk_cloudwatchlogs::types::OrderBy::LastEventTime)
                .descending(true)
                .into_paginator()
                .send();
            while rows.len() < limit {
                let Some(page) = pages.next().await else {
                    break;
                };
                rows.extend(
                    page.map_err(AwlError::sdk)?
                        .log_streams()
                        .iter()
                        .map(|stream| {
                            serde_json::json!({
                                "log_stream_name": stream.log_stream_name(),
                                "last_event": stream.last_event_timestamp().map(format_millis),
                            })
                        }),
                );
            }
            rows.truncate(limit);
            output::emit(globals, Output::Many(rows))
        }
        LogsSubcommand::Tail(args) => tail(globals, &client, &args.group, &args.options).await,
        LogsSubcommand::Get(args) => get(globals, &client, args).await,
    }
}

/// Sliding-window cursor and deduplicator for `logs tail`.
struct TailCursor {
    initial_start: i64,
    high_water: i64,
    lookback_ms: i64,
    seen: HashMap<String, i64>,
    remaining: Option<usize>,
}

impl TailCursor {
    fn new(initial_start: i64, follow: bool, limit: Option<usize>) -> Self {
        Self {
            initial_start,
            high_water: initial_start,
            lookback_ms: if follow { FOLLOW_LOOKBACK_MS } else { 0 },
            seen: HashMap::new(),
            remaining: if follow { None } else { limit },
        }
    }

    fn is_exhausted(&self) -> bool {
        self.remaining == Some(0)
    }

    fn query_start(&self) -> i64 {
        self.high_water
            .saturating_sub(self.lookback_ms)
            .max(self.initial_start)
    }

    /// Record an event and return `true` if it should be emitted.
    fn accept(
        &mut self,
        timestamp: i64,
        event_id: Option<&str>,
        stream: Option<&str>,
        message: Option<&str>,
    ) -> bool {
        if self.is_exhausted() {
            return false;
        }
        let key = match event_id.filter(|id| !id.is_empty()) {
            Some(id) => id.to_owned(),
            None => format!(
                "{timestamp}\0{}\0{}",
                stream.unwrap_or_default(),
                message.unwrap_or_default()
            ),
        };
        if self.seen.contains_key(&key) {
            return false;
        }
        if timestamp > self.high_water {
            self.high_water = timestamp;
        }
        self.seen.insert(key, timestamp);
        let floor = self.query_start();
        self.seen.retain(|_, ts| *ts >= floor);
        if let Some(remaining) = &mut self.remaining {
            *remaining -= 1;
        }
        true
    }
}

/// Print events from `--since` ago, page by page, then keep polling with
/// `--follow`. Events within the lookback window are de-duplicated by ID.
pub async fn tail(
    globals: &Globals,
    client: &aws_sdk_cloudwatchlogs::Client,
    group: &str,
    options: &TailOptions,
) -> Result<()> {
    let since = i64::try_from(options.since.as_millis()).unwrap_or(i64::MAX);
    let initial_start = chrono::Utc::now().timestamp_millis().saturating_sub(since);
    let mut cursor = TailCursor::new(initial_start, options.follow, options.limit);
    let mut emitter = StreamEmitter::new(globals);

    if cursor.is_exhausted() {
        return emitter.finish();
    }

    loop {
        let mut pages = client
            .filter_log_events()
            .log_group_name(group)
            .start_time(cursor.query_start())
            .set_filter_pattern(options.filter.clone())
            .set_log_stream_names((!options.stream.is_empty()).then(|| options.stream.clone()))
            .into_paginator()
            .send();
        while let Some(page) = pages.next().await {
            let page = page.map_err(AwlError::sdk)?;
            let mut rows = Vec::new();
            for event in page.events() {
                let timestamp = event.timestamp().unwrap_or_default();
                if !cursor.accept(
                    timestamp,
                    event.event_id(),
                    event.log_stream_name(),
                    event.message(),
                ) {
                    if cursor.is_exhausted() {
                        break;
                    }
                    continue;
                }
                rows.push(event_row(
                    event.timestamp(),
                    event.log_stream_name(),
                    event.message(),
                ));
                if cursor.is_exhausted() {
                    break;
                }
            }
            if !rows.is_empty() {
                emitter.push_batch(rows)?;
            }
            if cursor.is_exhausted() {
                return emitter.finish();
            }
        }
        if !options.follow {
            return emitter.finish();
        }
        tokio::time::sleep(FOLLOW_POLL).await;
    }
}

async fn get(
    globals: &Globals,
    client: &aws_sdk_cloudwatchlogs::Client,
    args: &LogsGetArgs,
) -> Result<()> {
    let mut remaining = args.limit.unwrap_or(usize::MAX);
    let mut token: Option<String> = None;
    let mut emitter = StreamEmitter::new(globals);
    while remaining > 0 {
        let response = client
            .get_log_events()
            .log_group_name(&args.group)
            .log_stream_name(&args.stream)
            .start_from_head(true)
            .set_next_token(token.clone())
            .send()
            .await
            .map_err(AwlError::sdk)?;
        let rows = response
            .events()
            .iter()
            .take(remaining)
            .map(|event| event_row(event.timestamp(), Some(&args.stream), event.message()))
            .collect::<Vec<_>>();
        remaining -= rows.len();
        if !rows.is_empty() {
            emitter.push_batch(rows)?;
        }
        // The forward token repeats once the end of the stream is reached.
        let next = response.next_forward_token().map(str::to_owned);
        if next.is_none() || next == token {
            break;
        }
        token = next;
    }
    emitter.finish()
}

fn event_row(
    timestamp: Option<i64>,
    stream: Option<&str>,
    message: Option<&str>,
) -> serde_json::Value {
    serde_json::json!({
        "timestamp": timestamp.map(format_millis),
        "log_stream_name": stream,
        "message": message.map(|message| message.trim_end_matches(['\r', '\n'])),
    })
}

fn format_millis(millis: i64) -> String {
    chrono::DateTime::from_timestamp_millis(millis)
        .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
        .unwrap_or_else(|| millis.to_string())
}

#[cfg(test)]
mod tests {
    use super::{FOLLOW_LOOKBACK_MS, TailCursor};

    #[test]
    fn limit_zero_is_immediately_exhausted_without_underflow() {
        let mut cursor = TailCursor::new(1000, false, Some(0));
        assert!(cursor.is_exhausted());
        assert!(!cursor.accept(1000, Some("e1"), Some("s1"), Some("hi")));
        assert!(cursor.is_exhausted());
    }

    #[test]
    fn follow_lookback_catches_late_ingested_events_without_duplicates() {
        let mut cursor = TailCursor::new(1000, true, None);
        // Poll 1: stream A emits at t=5000.
        assert!(cursor.accept(5000, Some("e1"), Some("a"), Some("first")));
        assert!(cursor.query_start() <= 3000);

        // Poll 2 returns both e1 (t=5000) and late-ingested e2 (t=3000) from stream B.
        assert!(!cursor.accept(5000, Some("e1"), Some("a"), Some("first")));
        assert!(cursor.accept(3000, Some("e2"), Some("b"), Some("late")));
        assert!(!cursor.accept(3000, Some("e2"), Some("b"), Some("late")));

        // Advancing far ahead prunes stale IDs outside the lookback window.
        let later = 5000 + FOLLOW_LOOKBACK_MS + 5000;
        assert!(cursor.accept(later, Some("e3"), Some("a"), Some("later")));
        assert!(cursor.query_start() > 5000);
        assert_eq!(cursor.seen.len(), 1);
    }

    #[test]
    fn missing_event_ids_at_same_millisecond_do_not_collide() {
        let mut cursor = TailCursor::new(1000, true, None);
        assert!(cursor.accept(1000, None, Some("s1"), Some("one")));
        assert!(cursor.accept(1000, None, Some("s1"), Some("two")));
        assert!(!cursor.accept(1000, None, Some("s1"), Some("one")));
    }
}
