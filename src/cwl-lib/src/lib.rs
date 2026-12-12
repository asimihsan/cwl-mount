/*
 * Copyright Kitten Cat LLC. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0.
 */

#[macro_use]
extern crate derivative;

use std::sync::Arc;

use aws_config::{BehaviorVersion, Region};
use aws_sdk_cloudwatchlogs::error::DisplayErrorContext;
use aws_sdk_cloudwatchlogs::Client;
use bytes::Bytes;
use chrono::DateTime;
use chrono::Duration;
use chrono::TimeZone;
use chrono::Utc;
use format_cwl_log_event::FilteredLogEvent;
use futures::future::try_join_all;
use leaky_bucket::RateLimiter;
use lru::LruCache;
use regexes::LogGroupNameMatcher;
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::{debug, info, instrument, trace, warn};

#[derive(Error, Debug)]
pub enum CloudWatchLogsError {
    #[error("CloudWatch Logs SDK describe logs error")]
    DescribeLogGroupsError(
        #[from]
        aws_sdk_cloudwatchlogs::error::SdkError<
            aws_sdk_cloudwatchlogs::operation::describe_log_groups::DescribeLogGroupsError,
        >,
    ),

    #[error("CloudWatch Logs SDK filter log events error")]
    FilterLogEventsError(
        #[from]
        aws_sdk_cloudwatchlogs::error::SdkError<
            aws_sdk_cloudwatchlogs::operation::filter_log_events::FilterLogEventsError,
        >,
    ),

    #[error("CloudWatch Logs SDK start live tail error")]
    StartLiveTailError(
        #[from]
        aws_sdk_cloudwatchlogs::error::SdkError<
            aws_sdk_cloudwatchlogs::operation::start_live_tail::StartLiveTailError,
        >,
    ),

    #[error("CloudWatch Logs live tail stream error: {0}")]
    LiveTailStreamError(String),

    #[error("failed to convert CloudWatch filtered log event: {0}")]
    FailedToConvertCloudWatchFilteredLogEvent(String),

    #[error("Invalid GetLogsToDisplay message: {0}")]
    InvalidGetLogsToDisplayMessage(String),

    #[error("No CloudWatch Logs log groups match filter: {0}")]
    NoCloudWatchLogGroupsMatchFilter(String),

    #[error("the CloudWatch Logs actor is not available (its task ended or dropped the request)")]
    ActorUnavailable,

    #[error("unknown cloudwatch logs error")]
    Unknown,
}

/// CloudWatch Logs live tail supports at most this many log groups per session.
pub const MAX_LIVE_TAIL_LOG_GROUPS: usize = 10;

/// Number of consecutive failed live tail connection attempts before `tail_log_events` gives up.
const MAX_CONSECUTIVE_TAIL_FAILURES: u32 = 5;

/// Why a set of log groups cannot be live tailed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LogGroupSelectionError {
    /// No log groups matched.
    NoneMatched,
    /// More than `MAX_LIVE_TAIL_LOG_GROUPS` matched. Holds the number that matched.
    TooMany(usize),
}

/// Check that the number of matched log groups is usable for live tail (1 to 10).
pub fn check_log_group_count(count: usize) -> Result<(), LogGroupSelectionError> {
    match count {
        0 => Err(LogGroupSelectionError::NoneMatched),
        n if n > MAX_LIVE_TAIL_LOG_GROUPS => Err(LogGroupSelectionError::TooMany(n)),
        _ => Ok(()),
    }
}

/// Pick the ARN to use for StartLiveTail. StartLiveTail rejects ARNs ending in `:*` (the format of the
/// legacy `arn` field), so prefer `log_group_arn` and strip a trailing `:*` from whatever we use.
pub fn normalize_log_group_arn(log_group_arn: Option<&str>, arn: Option<&str>) -> Option<String> {
    log_group_arn
        .or(arn)
        .map(|a| a.strip_suffix(":*").unwrap_or(a).to_string())
}

/// Map a `logGroupIdentifier` echoed by the service back to a log group name. Matches the ARN with or
/// without a trailing `:*`, a bare name, or an `account:name` identifier. Falls back to the identifier.
pub fn log_group_name_for_identifier(log_groups: &[(String, String)], identifier: &str) -> String {
    let identifier_trimmed = identifier.strip_suffix(":*").unwrap_or(identifier);
    log_groups
        .iter()
        .find(|(name, arn)| {
            let arn = arn.strip_suffix(":*").unwrap_or(arn);
            arn == identifier_trimmed
                || name == identifier_trimmed
                || identifier_trimmed.ends_with(&format!(":{}", name))
        })
        .map(|(name, _)| name.clone())
        .unwrap_or_else(|| identifier.to_string())
}

/// Backoff before reconnecting a live tail session after `consecutive_failures` failures in a row:
/// 1s, 2s, 4s, 8s, then capped at 16s. Zero failures (a clean session end) waits 1s.
pub fn reconnect_backoff(consecutive_failures: u32) -> std::time::Duration {
    std::time::Duration::from_secs(1u64 << consecutive_failures.saturating_sub(1).min(4))
}

/// Render an error and all of its sources, e.g. `outer: inner: root`.
pub fn error_chain(err: &(dyn std::error::Error + 'static)) -> String {
    DisplayErrorContext(err).to_string()
}

fn convert_to_filtered_log_event(
    log_group_name: impl Into<std::string::String>,
    value: aws_sdk_cloudwatchlogs::types::FilteredLogEvent,
) -> Result<format_cwl_log_event::FilteredLogEvent, CloudWatchLogsError> {
    let event_id = match value.event_id {
        Some(event_id) => Ok(event_id),
        None => Err(CloudWatchLogsError::FailedToConvertCloudWatchFilteredLogEvent(
            "event_id missing".to_string(),
        )),
    }?;
    let ingestion_time = match value.ingestion_time {
        Some(ingestion_time) => Ok(chrono::Utc.timestamp_millis(ingestion_time)),
        None => Err(CloudWatchLogsError::FailedToConvertCloudWatchFilteredLogEvent(
            "ingestion_time missing".to_string(),
        )),
    }?;
    let log_stream_name = match value.log_stream_name {
        Some(log_stream_name) => Ok(log_stream_name),
        None => Err(CloudWatchLogsError::FailedToConvertCloudWatchFilteredLogEvent(
            "log_stream_name missing".to_string(),
        )),
    }?;
    let message = match value.message {
        Some(message) => Ok(message),
        None => Err(CloudWatchLogsError::FailedToConvertCloudWatchFilteredLogEvent(
            "message missing".to_string(),
        )),
    }?;
    let timestamp = match value.timestamp {
        Some(timestamp) => Ok(chrono::Utc.timestamp_millis(timestamp)),
        None => Err(CloudWatchLogsError::FailedToConvertCloudWatchFilteredLogEvent(
            "timestamp missing".to_string(),
        )),
    }?;
    Ok(format_cwl_log_event::FilteredLogEvent::new(
        &log_group_name.into().clone(),
        &event_id,
        ingestion_time,
        &log_stream_name,
        &message,
        timestamp,
    ))
}

enum TailSessionOutcome {
    /// The service closed the stream.
    Ended {
        received_update: bool,
        lasted: std::time::Duration,
    },
    /// Connecting or reading failed. `error` includes the cause chain. `permanent` errors (authorization,
    /// bad parameters, missing resources) are not retried.
    Failed {
        received_update: bool,
        lasted: std::time::Duration,
        error: String,
        permanent: bool,
    },
    ReceiverDropped,
}

/// A session that lasted at least this long is considered healthy even if the service sent no update
/// (an idle log group), so ending it is not a failure.
pub const HEALTHY_TAIL_SESSION: std::time::Duration = std::time::Duration::from_secs(30);

/// A clean end without an update shorter than this means the service accepted and immediately closed the
/// stream. Like any other session without an update that is shorter than `HEALTHY_TAIL_SESSION`, it counts
/// as a failure.
pub const IMMEDIATE_TAIL_END: std::time::Duration = std::time::Duration::from_secs(5);

/// How a live tail session ended, for failure counting.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TailEndKind {
    /// The service closed the stream cleanly.
    Clean,
    /// Connecting failed or the stream returned an error.
    Error,
}

/// New consecutive failure count after a session ended. A session that delivered an update or lasted at
/// least `HEALTHY_TAIL_SESSION` resets the count (an error after such a session counts as the first
/// failure). Everything else counts as a failure: errors, and clean ends with no update that lasted less
/// than `HEALTHY_TAIL_SESSION` (including the `IMMEDIATE_TAIL_END` to `HEALTHY_TAIL_SESSION` band, so a
/// flapping stream eventually gives up). The reconnect backoff grows with the count.
pub fn next_consecutive_failures(
    current: u32,
    kind: TailEndKind,
    received_update: bool,
    lasted: std::time::Duration,
) -> u32 {
    let healthy = received_update || lasted >= HEALTHY_TAIL_SESSION;
    match (kind, healthy) {
        (TailEndKind::Clean, true) => 0,
        (TailEndKind::Error, true) => 1,
        (_, false) => current.saturating_add(1),
    }
}

/// Whether a failed StartLiveTail call can never succeed on retry, from the error `code` (if any) and the
/// raw `http_status` (if there was a response). Only clearly permanent conditions qualify:
/// * validation-type codes (`InvalidOperationException`, `InvalidParameterException`,
///   `ResourceNotFoundException`, `ValidationException`), and
/// * credential/authorization codes (`AccessDenied*`, `UnrecognizedClientException`, `InvalidClientTokenId`),
///   but only when the tail never worked for this mount (`has_ever_worked` false); after that they are
///   treated as credential rotation and retried.
/// A status, when known, must be 400, 403 or 404. Everything else (expired tokens, signature/clock-skew
/// errors, throttling, 5xx, dispatch/timeouts, unknown codes) is retryable.
pub fn is_permanent_error_code(code: Option<&str>, http_status: Option<u16>, has_ever_worked: bool) -> bool {
    if matches!(http_status, Some(s) if !matches!(s, 400 | 403 | 404)) {
        return false;
    }
    let code = match code {
        Some(code) => code,
        None => return false,
    };
    match code {
        "InvalidOperationException"
        | "InvalidParameterException"
        | "ResourceNotFoundException"
        | "ValidationException" => true,
        "UnrecognizedClientException" | "InvalidClientTokenId" => !has_ever_worked,
        c if c.starts_with("AccessDenied") => !has_ever_worked,
        _ => false,
    }
}

/// `is_permanent_error_code` for a StartLiveTail error. The modeled errors are classified by variant;
/// anything else by its error code. `http_status` is the raw response status when there was one.
pub fn is_permanent_start_live_tail_error(
    err: &aws_sdk_cloudwatchlogs::operation::start_live_tail::StartLiveTailError,
    http_status: Option<u16>,
    has_ever_worked: bool,
) -> bool {
    use aws_sdk_cloudwatchlogs::error::ProvideErrorMetadata;
    use aws_sdk_cloudwatchlogs::operation::start_live_tail::StartLiveTailError as E;
    let code = match err {
        E::AccessDeniedException(_) => Some("AccessDeniedException"),
        E::InvalidOperationException(_) => Some("InvalidOperationException"),
        E::InvalidParameterException(_) => Some("InvalidParameterException"),
        E::ResourceNotFoundException(_) => Some("ResourceNotFoundException"),
        E::LimitExceededException(_) | E::SessionTimeoutException(_) | E::SessionStreamingException(_) => {
            None
        }
        other => other.code(),
    };
    is_permanent_error_code(code, http_status, has_ever_worked)
}

/// Pick the log group named exactly `wanted` from `(name, log_group_arn, arn)` candidates (a prefix lookup
/// can return longer names) and return its normalized ARN.
fn find_exact_log_group<'a>(
    wanted: &str,
    candidates: impl IntoIterator<Item = (Option<&'a str>, Option<&'a str>, Option<&'a str>)>,
) -> Option<(String, String)> {
    candidates
        .into_iter()
        .filter(|(name, _, _)| *name == Some(wanted))
        .find_map(|(_, log_group_arn, arn)| normalize_log_group_arn(log_group_arn, arn))
        .map(|arn| (wanted.to_string(), arn))
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct TimeBounds {
    pub first_event_time: DateTime<Utc>,
    pub last_event_time: DateTime<Utc>,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
struct CacheKey {
    pub log_group_name_matcher: LogGroupNameMatcher,
    pub time_bounds: TimeBounds,
    pub formatter: format_cwl_log_event::LogFormatter,
}

#[derive(Clone, Debug)]
struct CacheValue {
    pub data_to_display: Bytes,
}

#[derive(Derivative)]
#[derivative(Clone, Debug)]
pub struct CloudWatchLogsImpl {
    #[derivative(Debug = "ignore")]
    client: aws_sdk_cloudwatchlogs::Client,

    #[derivative(Debug = "ignore")]
    rate_limiter: Arc<RateLimiter>,
}

impl CloudWatchLogsImpl {
    #[instrument(level = "debug")]
    pub async fn new<T: std::fmt::Debug + Into<String>>(tps: usize, region: Option<T>) -> Self {
        let mut config = aws_config::defaults(BehaviorVersion::latest());
        if let Some(region) = region {
            config = config.region(Region::new(region.into()));
        }
        let config = config.load().await;
        let client = Client::new(&config);
        Self {
            client,
            rate_limiter: Self::build_rate_limiter(tps),
        }
    }

    fn build_rate_limiter(tps: usize) -> Arc<RateLimiter> {
        Arc::new(
            RateLimiter::builder()
                .max(tps)
                .initial(tps)
                .refill(tps)
                .interval(std::time::Duration::from_secs(1))
                .build(),
        )
    }

    #[cfg(test)]
    fn from_client(client: Client, tps: usize) -> Self {
        Self {
            client,
            rate_limiter: Self::build_rate_limiter(tps),
        }
    }

    #[instrument(level = "debug", skip(self))]
    pub async fn get_log_group_names(&self) -> Result<Vec<String>, CloudWatchLogsError> {
        const LOG_GROUP_LIMIT: i32 = 50;
        let mut result = Vec::new();
        let mut next_token: Option<String> = None;
        loop {
            self.rate_limiter.acquire_one().await;
            let req = self
                .client
                .describe_log_groups()
                .limit(LOG_GROUP_LIMIT)
                .set_next_token(next_token.clone());
            let resp = match req.send().await {
                Ok(inner) => Ok(inner),
                Err(err) => Err(CloudWatchLogsError::DescribeLogGroupsError(err)),
            }?;
            let log_groups = resp.log_groups();
            if log_groups.is_empty() {
                break;
            }
            log_groups
                .into_iter()
                .map(|log_group| log_group.log_group_name().unwrap().to_string())
                .for_each(|log_group| result.push(log_group));
            if resp.next_token.is_none() {
                break;
            }
            next_token = resp.next_token;
        }
        Ok(result)
    }

    /// Like `get_log_group_names` but returns `(name, arn)` pairs. Live tail needs ARNs.
    #[instrument(level = "debug", skip(self))]
    pub async fn get_log_groups(&self) -> Result<Vec<(String, String)>, CloudWatchLogsError> {
        let mut result = Vec::new();
        let mut next_token: Option<String> = None;
        loop {
            self.rate_limiter.acquire_one().await;
            let resp = self
                .client
                .describe_log_groups()
                .limit(50)
                .set_next_token(next_token.clone())
                .send()
                .await?;
            for lg in resp.log_groups() {
                let arn = normalize_log_group_arn(lg.log_group_arn(), lg.arn());
                if let (Some(name), Some(arn)) = (lg.log_group_name(), arn) {
                    result.push((name.to_string(), arn));
                }
            }
            match resp.next_token {
                Some(token) => next_token = Some(token),
                None => break,
            }
        }
        Ok(result)
    }

    /// Find the log group with exactly this name, returning `(name, arn)`. Uses `log_group_name_prefix` so
    /// the whole account is not listed; the prefix result is then filtered to an exact match.
    #[instrument(level = "debug", skip(self))]
    pub async fn get_log_groups_by_exact_name(
        &self,
        log_group_name: &str,
    ) -> Result<Vec<(String, String)>, CloudWatchLogsError> {
        let mut next_token: Option<String> = None;
        loop {
            self.rate_limiter.acquire_one().await;
            let resp = self
                .client
                .describe_log_groups()
                .log_group_name_prefix(log_group_name)
                .limit(50)
                .set_next_token(next_token.clone())
                .send()
                .await?;
            let found = find_exact_log_group(
                log_group_name,
                resp.log_groups()
                    .iter()
                    .map(|lg| (lg.log_group_name(), lg.log_group_arn(), lg.arn())),
            );
            if let Some(found) = found {
                return Ok(vec![found]);
            }
            match resp.next_token {
                Some(token) => next_token = Some(token),
                None => return Ok(vec![]),
            }
        }
    }

    /// Stream new log events from the given log groups using the CloudWatch Logs `StartLiveTail` API.
    ///
    /// `log_groups` are `(name, arn)` pairs; CloudWatch allows at most 10 per session. Events are sent on
    /// `tx` as they arrive. An optional `filter_pattern` uses CloudWatch filter pattern syntax.
    ///
    /// When the service ends a session (it caps sessions at 3 hours) or the connection fails, this
    /// reconnects after a short backoff. Events ingested while disconnected are not replayed, so there is a
    /// small gap of a second or more across a reconnect; nothing is duplicated. Returns `Ok(())` only when
    /// the receiver is dropped, and `Err` after `MAX_CONSECUTIVE_TAIL_FAILURES` consecutive failed attempts
    /// (see `next_consecutive_failures`) or immediately on a non-retryable error such as AccessDenied.
    #[instrument(level = "debug", skip(self, tx))]
    pub async fn tail_log_events(
        &self,
        log_groups: Vec<(String, String)>,
        filter_pattern: Option<String>,
        tx: mpsc::Sender<FilteredLogEvent>,
    ) -> Result<(), CloudWatchLogsError> {
        let mut consecutive_failures: u32 = 0;
        // Whether any session of this tail delivered an update, i.e. credentials and permissions work.
        let mut has_ever_worked = false;
        loop {
            if tx.is_closed() {
                return Ok(());
            }
            let outcome = self
                .run_live_tail_session(&log_groups, &filter_pattern, &tx, has_ever_worked)
                .await;
            match outcome {
                TailSessionOutcome::ReceiverDropped => return Ok(()),
                TailSessionOutcome::Ended {
                    received_update,
                    lasted,
                } => {
                    has_ever_worked |= received_update;
                    consecutive_failures = next_consecutive_failures(
                        consecutive_failures,
                        TailEndKind::Clean,
                        received_update,
                        lasted,
                    );
                    warn!("live tail session ended by the service, reconnecting");
                }
                TailSessionOutcome::Failed {
                    permanent: true,
                    error,
                    ..
                } => {
                    warn!("live tail failed with a non-retryable error: {}", error);
                    return Err(CloudWatchLogsError::LiveTailStreamError(error));
                }
                TailSessionOutcome::Failed {
                    received_update,
                    lasted,
                    error,
                    ..
                } => {
                    has_ever_worked |= received_update;
                    consecutive_failures = next_consecutive_failures(
                        consecutive_failures,
                        TailEndKind::Error,
                        received_update,
                        lasted,
                    );
                    warn!(
                        "live tail failed (attempt {} of {}): {}",
                        consecutive_failures, MAX_CONSECUTIVE_TAIL_FAILURES, error
                    );
                    if consecutive_failures >= MAX_CONSECUTIVE_TAIL_FAILURES {
                        return Err(CloudWatchLogsError::LiveTailStreamError(error));
                    }
                }
            }
            if consecutive_failures >= MAX_CONSECUTIVE_TAIL_FAILURES {
                return Err(CloudWatchLogsError::LiveTailStreamError(
                    "live tail session repeatedly ended without delivering data".to_string(),
                ));
            }
            let backoff = reconnect_backoff(consecutive_failures);
            info!("reconnecting live tail in {:?}", backoff);
            tokio::select! {
                _ = tokio::time::sleep(backoff) => {}
                _ = tx.closed() => return Ok(()),
            }
        }
    }

    /// Run one live tail session until it ends, fails, or the receiver goes away.
    async fn run_live_tail_session(
        &self,
        log_groups: &[(String, String)],
        filter_pattern: &Option<String>,
        tx: &mpsc::Sender<FilteredLogEvent>,
        has_ever_worked: bool,
    ) -> TailSessionOutcome {
        use aws_sdk_cloudwatchlogs::types::StartLiveTailResponseStream;

        let mut req = self.client.start_live_tail();
        for (_, arn) in log_groups {
            req = req.log_group_identifiers(arn);
        }
        if let Some(pattern) = filter_pattern {
            req = req.log_event_filter_pattern(pattern);
        }
        self.rate_limiter.acquire_one().await;
        let started = std::time::Instant::now();
        let mut stream = match req.send().await {
            Ok(output) => output.response_stream,
            Err(e) => {
                let permanent = match &e {
                    aws_sdk_cloudwatchlogs::error::SdkError::ServiceError(ctx) => {
                        is_permanent_start_live_tail_error(
                            ctx.err(),
                            Some(ctx.raw().status().as_u16()),
                            has_ever_worked,
                        )
                    }
                    _ => false,
                };
                return TailSessionOutcome::Failed {
                    received_update: false,
                    lasted: started.elapsed(),
                    error: DisplayErrorContext(&e).to_string(),
                    permanent,
                };
            }
        };
        let mut received_update = false;
        let mut warned_sampled = false;
        loop {
            let event = match stream.recv().await {
                Ok(event) => event,
                Err(e) => {
                    return TailSessionOutcome::Failed {
                        received_update,
                        lasted: started.elapsed(),
                        error: DisplayErrorContext(&e).to_string(),
                        permanent: false,
                    };
                }
            };
            match event {
                None => {
                    return TailSessionOutcome::Ended {
                        received_update,
                        lasted: started.elapsed(),
                    }
                }
                Some(StartLiveTailResponseStream::SessionUpdate(update)) => {
                    received_update = true;
                    let sampled = update.session_metadata().map(|m| m.sampled()).unwrap_or(false);
                    if sampled && !warned_sampled {
                        warned_sampled = true;
                        warn!("live tail session is sampled: the event rate exceeds the service limit and some events are being dropped");
                    }
                    for e in update.session_results() {
                        let identifier = e.log_group_identifier().unwrap_or_default();
                        let log_group_name = log_group_name_for_identifier(log_groups, identifier);
                        let timestamp = Utc.timestamp_millis(e.timestamp().unwrap_or_default());
                        let ingestion_time = Utc.timestamp_millis(e.ingestion_time().unwrap_or_default());
                        let log_event = format_cwl_log_event::FilteredLogEvent::new(
                            &log_group_name,
                            // Live tail events do not carry an event ID.
                            "",
                            ingestion_time,
                            e.log_stream_name().unwrap_or_default(),
                            e.message().unwrap_or_default(),
                            timestamp,
                        );
                        if tx.send(log_event).await.is_err() {
                            return TailSessionOutcome::ReceiverDropped;
                        }
                    }
                }
                Some(_) => {}
            }
        }
    }

    #[instrument(level = "debug", skip(self))]
    pub async fn get_log_events(
        &self,
        log_group_name: String,
        start_time: Option<DateTime<Utc>>,
        end_time: Option<DateTime<Utc>>,
        limit: Option<i32>,
    ) -> Result<Vec<FilteredLogEvent>, CloudWatchLogsError> {
        const LOGS_BATCH_SIZE: i32 = 10_000;
        let mut events = Vec::with_capacity(LOGS_BATCH_SIZE as usize);
        let mut next_token: Option<String> = None;
        let limit = limit.unwrap_or(usize::MAX as i32) as usize;
        loop {
            debug!("tick, start_time: {:?}, end_time: {:?}", start_time, end_time);
            self.rate_limiter.acquire_one().await;
            let mut req = self
                .client
                .filter_log_events()
                .log_group_name(&log_group_name)
                .limit(LOGS_BATCH_SIZE as i32)
                .set_next_token(next_token);
            if let Some(start_time) = start_time {
                req = req.start_time(start_time.timestamp_millis());
            }
            if let Some(end_time) = end_time {
                req = req.end_time(end_time.timestamp_millis());
            }
            let resp = match req.send().await {
                Ok(inner) => Ok(inner),
                Err(err) => Err(CloudWatchLogsError::FilterLogEventsError(err)),
            }?;
            for event in resp.events.unwrap_or(vec![]) {
                let event = convert_to_filtered_log_event(&log_group_name, event)?;
                if events.len() >= limit {
                    return Ok(events);
                }
                events.push(event);
            }
            if resp.next_token.is_none() {
                break;
            }
            next_token = resp.next_token;
        }
        Ok(events)
    }

    #[instrument(level = "debug", skip(self))]
    pub async fn get_first_event_time_for_log_group(
        &self,
        log_group_name: String,
    ) -> Result<Option<DateTime<Utc>>, CloudWatchLogsError> {
        let search_window: chrono::Duration = Duration::days(365 * 5);
        let last_event_time = Utc::now();
        let mut first_event_time = last_event_time - search_window;
        let log_group_name = log_group_name.into();
        let log_events = self
            .get_log_events(
                log_group_name,
                Some(first_event_time),
                Some(last_event_time),
                Some(1),
            )
            .await?;
        if let Some(log_event) = log_events.first() {
            first_event_time = log_event.timestamp;
        } else {
            return Ok(None);
        }

        Ok(Some(first_event_time))
    }
}

/// Whether a read of the logs display cache is used or skipped.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum CachePolicy {
    /// Normal behavior: serve from the cache when present and store cacheable results.
    UseCache,
    /// Neither read from nor write to the cache; always fetch fresh data from CloudWatch Logs.
    Bypass,
}

/// Only ranges that ended more than this many minutes ago are cached, so recently ingested events are not missed.
const CACHEABLE_AFTER_MINUTES: i64 = 5;

fn is_cacheable(cache_key: &CacheKey, now: DateTime<Utc>) -> bool {
    now - cache_key.time_bounds.last_event_time > Duration::minutes(CACHEABLE_AFTER_MINUTES)
}

fn should_read_cache(policy: CachePolicy) -> bool {
    policy == CachePolicy::UseCache
}

fn should_write_cache(policy: CachePolicy, cache_key: &CacheKey, now: DateTime<Utc>) -> bool {
    policy == CachePolicy::UseCache && is_cacheable(cache_key, now)
}

#[instrument(level = "debug", skip(cwl, cache))]
async fn get_logs_to_display(
    log_group_name_matcher: LogGroupNameMatcher,
    start_time: DateTime<Utc>,
    end_time: DateTime<Utc>,
    formatter: format_cwl_log_event::LogFormatter,
    cwl: Arc<CloudWatchLogsImpl>,
    cache: Arc<tokio::sync::Mutex<LruCache<CacheKey, CacheValue>>>,
    cache_policy: CachePolicy,
) -> Result<Bytes, CloudWatchLogsError> {
    let cache_key = CacheKey {
        log_group_name_matcher: log_group_name_matcher.clone(),
        time_bounds: TimeBounds {
            first_event_time: start_time,
            last_event_time: end_time,
        },
        formatter: formatter.clone(),
    };
    debug!("get_logs_to_display. cache_key: {:?}", cache_key);
    let cache = Arc::clone(&cache);
    if should_read_cache(cache_policy) {
        let mut cache = cache.lock().await;
        if let Some(value) = cache.get(&cache_key) {
            return Ok(value.data_to_display.clone());
        }
    }
    let log_group_names: Vec<String> = cwl
        .get_log_group_names()
        .await?
        .into_iter()
        .filter(|log_group_name| log_group_name_matcher.is_match(log_group_name))
        .collect();
    let mut tasks = vec![];
    for log_group_name in log_group_names.into_iter() {
        let cwl = Arc::clone(&cwl);
        let handle: JoinHandle<Vec<FilteredLogEvent>> = tokio::spawn(async move {
            debug!(
                "get_logs_to_display spawning to get logs for log_group_name {}",
                log_group_name
            );
            let logs = cwl
                .get_log_events(log_group_name, Some(start_time), Some(end_time), None)
                .await
                .unwrap();
            return logs;
        });
        tasks.push(handle);
    }
    let mut logs: Vec<FilteredLogEvent> = try_join_all(tasks)
        .await
        .unwrap()
        .into_iter()
        .flat_map(|e| e)
        .collect();
    logs.sort_by_key(|l| l.timestamp);

    trace!("logs: {:?}", logs);
    let data: Bytes = logs
        .into_iter()
        .map(|log| formatter.format(log))
        .collect::<Vec<String>>()
        .join("\n")
        .into();
    if should_write_cache(cache_policy, &cache_key, Utc::now()) {
        let mut cache = cache.lock().await;
        cache.put(
            cache_key,
            CacheValue {
                data_to_display: data.clone(),
            },
        );
    }
    Ok(data)
}

// See: https://ryhl.io/blog/actors-with-tokio/
#[derive(Debug)]
enum CloudWatchLogsMessage {
    GetLogGroupNames {
        respond_to: oneshot::Sender<Result<Vec<String>, CloudWatchLogsError>>,
    },
    GetLogEvents {
        log_group_name: String,
        start_time: Option<DateTime<Utc>>,
        end_time: Option<DateTime<Utc>>,
        limit: Option<i32>,
        respond_to: oneshot::Sender<Result<Vec<FilteredLogEvent>, CloudWatchLogsError>>,
    },
    GetFirstEventTimeForLogGroup {
        log_group_name: String,
        respond_to: oneshot::Sender<Result<Option<DateTime<Utc>>, CloudWatchLogsError>>,
    },
    GetLogsToDisplay {
        log_group_name: Option<String>,
        log_group_filter: Option<String>,
        start_time: DateTime<Utc>,
        end_time: DateTime<Utc>,
        formatter: format_cwl_log_event::LogFormatter,
        cache_policy: CachePolicy,
        respond_to: oneshot::Sender<Result<Bytes, CloudWatchLogsError>>,
    },
}

#[derive(Debug)]
struct CloudWatchLogsActor {
    cwl: Arc<CloudWatchLogsImpl>,
    logs_display_cache: Arc<tokio::sync::Mutex<LruCache<CacheKey, CacheValue>>>,
}

impl CloudWatchLogsActor {
    fn new(cwl: CloudWatchLogsImpl) -> Self {
        let cache_capacity = Duration::hours(1).num_minutes() as usize;
        CloudWatchLogsActor {
            cwl: Arc::new(cwl),
            logs_display_cache: Arc::new(tokio::sync::Mutex::new(LruCache::new(cache_capacity))),
        }
    }

    #[instrument(level = "debug", skip(self))]
    async fn handle_message(&self, msg: CloudWatchLogsMessage) {
        match msg {
            CloudWatchLogsMessage::GetLogGroupNames { respond_to } => {
                let result = self.cwl.get_log_group_names().await;
                let _ = respond_to.send(result);
            }
            CloudWatchLogsMessage::GetLogEvents {
                log_group_name,
                start_time,
                end_time,
                limit,
                respond_to,
            } => {
                let result = self
                    .cwl
                    .get_log_events(log_group_name, start_time, end_time, limit)
                    .await;
                let _ = respond_to.send(result);
            }
            CloudWatchLogsMessage::GetFirstEventTimeForLogGroup {
                log_group_name,
                respond_to,
            } => {
                let result = self.cwl.get_first_event_time_for_log_group(log_group_name).await;
                let _ = respond_to.send(result);
            }
            CloudWatchLogsMessage::GetLogsToDisplay {
                log_group_name,
                log_group_filter,
                start_time,
                end_time,
                respond_to,
                formatter,
                cache_policy,
            } => {
                let pattern: String;
                if let Some(log_group_name) = log_group_name {
                    pattern = format!("^{}$", regex::escape(log_group_name.as_str()));
                } else if let Some(log_group_filter) = log_group_filter {
                    pattern = log_group_filter;
                } else {
                    let _ = respond_to.send(Err(CloudWatchLogsError::InvalidGetLogsToDisplayMessage(
                        "Must specify either log_group_name or log_group_filter".to_string(),
                    )));
                    return;
                }
                let matcher = LogGroupNameMatcher::new(&pattern);
                let cwl = Arc::clone(&self.cwl);
                let cache = Arc::clone(&self.logs_display_cache);
                let result =
                    get_logs_to_display(matcher, start_time, end_time, formatter, cwl, cache, cache_policy)
                        .await;
                let _ = respond_to.send(result);
            }
        }
    }
}

#[instrument(level = "debug", skip(actor, receiver))]
async fn run_cloud_watch_logs_actor(
    actor: Arc<CloudWatchLogsActor>,
    mut receiver: mpsc::Receiver<CloudWatchLogsMessage>,
) {
    while let Some(msg) = receiver.recv().await {
        debug!("actor sending msg {:?}...", msg);
        let actor = Arc::clone(&actor);
        tokio::spawn(async move { actor.handle_message(msg).await });
        debug!("actor finished sending msg");
    }
}

#[derive(Clone, Debug)]
pub struct CloudWatchLogsActorHandle {
    sender: mpsc::Sender<CloudWatchLogsMessage>,
}

impl CloudWatchLogsActorHandle {
    pub fn new(cwl: CloudWatchLogsImpl) -> Self {
        let (sender, receiver) = mpsc::channel(4);
        let actor = Arc::new(CloudWatchLogsActor::new(cwl));
        tokio::spawn(run_cloud_watch_logs_actor(actor, receiver));

        Self { sender }
    }

    #[instrument(level = "debug")]
    pub async fn get_log_group_names(&self) -> Result<Vec<String>, CloudWatchLogsError> {
        let (send, recv) = oneshot::channel();
        let msg = CloudWatchLogsMessage::GetLogGroupNames { respond_to: send };
        let _ = self.sender.send(msg).await;
        recv.await.unwrap_or(Err(CloudWatchLogsError::ActorUnavailable))
    }

    #[instrument(level = "debug")]
    pub async fn get_log_events(
        &self,
        log_group_name: String,
        start_time: Option<DateTime<Utc>>,
        end_time: Option<DateTime<Utc>>,
        limit: Option<i32>,
    ) -> Result<Vec<FilteredLogEvent>, CloudWatchLogsError> {
        let (send, recv) = oneshot::channel();
        let msg = CloudWatchLogsMessage::GetLogEvents {
            respond_to: send,
            log_group_name,
            start_time,
            end_time,
            limit,
        };
        let _ = self.sender.send(msg).await;
        recv.await.unwrap_or(Err(CloudWatchLogsError::ActorUnavailable))
    }

    #[instrument(level = "debug")]
    pub async fn get_first_event_time_for_log_group(
        &self,
        log_group_name: String,
    ) -> Result<Option<DateTime<Utc>>, CloudWatchLogsError> {
        let (send, recv) = oneshot::channel();
        let msg = CloudWatchLogsMessage::GetFirstEventTimeForLogGroup {
            respond_to: send,
            log_group_name,
        };
        let _ = self.sender.send(msg).await;
        recv.await.unwrap_or(Err(CloudWatchLogsError::ActorUnavailable))
    }

    #[instrument(level = "debug")]
    pub async fn get_logs_to_display(
        &self,
        log_group_name: Option<String>,
        log_group_filter: Option<String>,
        start_time: DateTime<Utc>,
        end_time: DateTime<Utc>,
        formatter: format_cwl_log_event::LogFormatter,
        cache_policy: CachePolicy,
    ) -> Result<Bytes, CloudWatchLogsError> {
        let (send, recv) = oneshot::channel();
        let msg = CloudWatchLogsMessage::GetLogsToDisplay {
            respond_to: send,
            log_group_name,
            log_group_filter,
            start_time,
            end_time,
            formatter,
            cache_policy,
        };
        let _ = self.sender.send(msg).await;
        recv.await.unwrap_or(Err(CloudWatchLogsError::ActorUnavailable))
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use chrono::Utc;

    use crate::*;

    fn cache_key_ending_at(last_event_time: DateTime<Utc>) -> CacheKey {
        CacheKey {
            log_group_name_matcher: LogGroupNameMatcher::new("^g$"),
            time_bounds: TimeBounds {
                first_event_time: last_event_time - Duration::minutes(1),
                last_event_time,
            },
            formatter: format_cwl_log_event::LogFormatter::new("{message}").unwrap(),
        }
    }

    #[test]
    fn is_cacheable_only_when_range_ended_over_five_minutes_ago() {
        let now = Utc.ymd(2024, 1, 1).and_hms(12, 0, 0);
        assert!(is_cacheable(
            &cache_key_ending_at(now - Duration::minutes(6)),
            now
        ));
        assert!(is_cacheable(
            &cache_key_ending_at(now - Duration::minutes(5) - Duration::nanoseconds(1)),
            now
        ));
        // Exactly 5 minutes is not "more than 5 minutes".
        assert!(!is_cacheable(
            &cache_key_ending_at(now - Duration::minutes(5)),
            now
        ));
        assert!(!is_cacheable(
            &cache_key_ending_at(now - Duration::minutes(4)),
            now
        ));
        assert!(!is_cacheable(
            &cache_key_ending_at(now + Duration::minutes(1)),
            now
        ));
    }

    #[test]
    fn use_cache_policy_reads_and_writes_old_ranges_only() {
        let now = Utc.ymd(2024, 1, 1).and_hms(12, 0, 0);
        let old = cache_key_ending_at(now - Duration::hours(1));
        let recent = cache_key_ending_at(now - Duration::minutes(5));
        assert!(should_read_cache(CachePolicy::UseCache));
        assert!(should_write_cache(CachePolicy::UseCache, &old, now));
        assert!(!should_write_cache(CachePolicy::UseCache, &recent, now));
    }

    #[test]
    fn bypass_policy_never_reads_or_writes() {
        let now = Utc.ymd(2024, 1, 1).and_hms(12, 0, 0);
        let old = cache_key_ending_at(now - Duration::days(30));
        let recent = cache_key_ending_at(now);
        assert!(!should_read_cache(CachePolicy::Bypass));
        assert!(!should_write_cache(CachePolicy::Bypass, &old, now));
        assert!(!should_write_cache(CachePolicy::Bypass, &recent, now));
    }

    #[test]
    fn debug_output_does_not_expose_credentials() {
        // Built offline from an explicit config: no environment mutation, never calls AWS.
        let credentials = aws_sdk_cloudwatchlogs::config::Credentials::new(
            "AKIAEXAMPLEEXAMPLE00",
            "secretexamplesecretexample000000000",
            None,
            None,
            "test",
        );
        let config = aws_sdk_cloudwatchlogs::Config::builder()
            .region(Region::new("us-east-1"))
            .behavior_version(BehaviorVersion::latest())
            .credentials_provider(credentials)
            .build();
        let cwl = CloudWatchLogsImpl::from_client(Client::from_conf(config), 5);
        let debug = format!("{:?}", cwl);
        let pretty = format!("{:#?}", cwl);
        for out in [&debug, &pretty] {
            assert!(!out.contains("access_key"), "{}", out);
            assert!(!out.contains("AKIAEXAMPLE"), "{}", out);
            assert!(!out.contains("secret"), "{}", out);
        }
    }

    #[test]
    fn test_list_log_groups() {
        let tps = 5;
        let region = Some("us-west-2");
        let cwl: CloudWatchLogsImpl = tokio_test::block_on(CloudWatchLogsImpl::new(tps, region));
        let res = tokio_test::block_on(cwl.get_log_group_names()).unwrap();
        res.iter().for_each(|l| println!("{}", l));
    }

    #[test]
    fn test_get_log_events() {
        let tps = 5;
        let region = Some("us-west-2");
        let cwl: CloudWatchLogsImpl = tokio_test::block_on(CloudWatchLogsImpl::new(tps, region));
        let log_group_name = "babynames-preprod-log-group-syslog".to_string();
        let start_time = Some(Utc.ymd(2021, 11, 26).and_hms(1, 0, 0));
        let end_time = Some(Utc.ymd(2021, 11, 26).and_hms(21, 0, 0));
        let res =
            tokio_test::block_on(cwl.get_log_events(log_group_name, start_time, end_time, None)).unwrap();
        res.iter().for_each(|l| println!("{:?}", l.message));
    }

    #[test]
    fn get_time_bounds_for_log_group() {
        let tps = 5;
        let region = Some("us-west-2");
        let cwl: CloudWatchLogsImpl = tokio_test::block_on(CloudWatchLogsImpl::new(tps, region));
        let log_group_name = "babynames-preprod-log-group-syslog".to_string();
        let res = tokio_test::block_on(cwl.get_first_event_time_for_log_group(log_group_name)).unwrap();
        println!("{:?}", res);
    }

    #[test]
    fn normalize_arn_prefers_log_group_arn_and_strips_suffix() {
        assert_eq!(
            normalize_log_group_arn(
                Some("arn:aws:logs:r:1:log-group:a"),
                Some("arn:aws:logs:r:1:log-group:a:*")
            ),
            Some("arn:aws:logs:r:1:log-group:a".to_string())
        );
        assert_eq!(
            normalize_log_group_arn(None, Some("arn:aws:logs:r:1:log-group:a:*")),
            Some("arn:aws:logs:r:1:log-group:a".to_string())
        );
        assert_eq!(
            normalize_log_group_arn(Some("arn:aws:logs:r:1:log-group:a:*"), None),
            Some("arn:aws:logs:r:1:log-group:a".to_string())
        );
        assert_eq!(normalize_log_group_arn(None, None), None);
    }

    fn groups() -> Vec<(String, String)> {
        vec![
            (
                "/aws/a".to_string(),
                "arn:aws:logs:r:1:log-group:/aws/a".to_string(),
            ),
            ("b".to_string(), "arn:aws:logs:r:1:log-group:b".to_string()),
        ]
    }

    #[test]
    fn identifier_maps_to_name() {
        let g = groups();
        assert_eq!(
            log_group_name_for_identifier(&g, "arn:aws:logs:r:1:log-group:/aws/a"),
            "/aws/a"
        );
        assert_eq!(
            log_group_name_for_identifier(&g, "arn:aws:logs:r:1:log-group:b:*"),
            "b"
        );
        assert_eq!(log_group_name_for_identifier(&g, "1:b"), "b");
        assert_eq!(log_group_name_for_identifier(&g, "b"), "b");
        assert_eq!(
            log_group_name_for_identifier(&g, "unknown:thing"),
            "unknown:thing"
        );
    }

    #[test]
    fn log_group_limit_check() {
        assert_eq!(check_log_group_count(0), Err(LogGroupSelectionError::NoneMatched));
        assert_eq!(check_log_group_count(1), Ok(()));
        assert_eq!(check_log_group_count(10), Ok(()));
        assert_eq!(
            check_log_group_count(11),
            Err(LogGroupSelectionError::TooMany(11))
        );
    }

    #[test]
    fn backoff_grows_and_is_capped() {
        let secs: Vec<u64> = (0..8).map(|n| reconnect_backoff(n).as_secs()).collect();
        assert_eq!(secs, vec![1, 1, 2, 4, 8, 16, 16, 16]);
    }

    #[test]
    fn failure_counting() {
        use std::time::Duration as D;
        use TailEndKind::*;
        // Healthy quiet session (no update, long) is not a failure and resets.
        assert_eq!(
            next_consecutive_failures(4, Clean, false, D::from_secs(3 * 3600)),
            0
        );
        assert_eq!(
            next_consecutive_failures(4, Clean, false, HEALTHY_TAIL_SESSION),
            0
        );
        // An update resets even for a short session.
        assert_eq!(next_consecutive_failures(4, Clean, true, D::from_secs(1)), 0);
        // Immediate clean end without an update is a failure.
        assert_eq!(next_consecutive_failures(2, Clean, false, D::from_secs(1)), 3);
        // In between (5s to 30s, no update): also a failure.
        assert_eq!(next_consecutive_failures(2, Clean, false, D::from_secs(10)), 3);
        assert_eq!(next_consecutive_failures(2, Clean, false, D::from_secs(29)), 3);
        // Errors count, unless the session was healthy first.
        assert_eq!(next_consecutive_failures(2, Error, false, D::from_secs(1)), 3);
        assert_eq!(next_consecutive_failures(2, Error, false, D::from_secs(40)), 1);
        assert_eq!(next_consecutive_failures(2, Error, true, D::from_secs(1)), 1);
        assert_eq!(
            next_consecutive_failures(u32::MAX, Error, false, D::ZERO),
            u32::MAX
        );
    }

    #[test]
    fn flapping_clean_sessions_reach_the_failure_limit() {
        use std::time::Duration as D;
        let mut failures = 0;
        let mut result = Ok(());
        for session in 1..=6 {
            failures = next_consecutive_failures(failures, TailEndKind::Clean, false, D::from_secs(10));
            if failures >= MAX_CONSECUTIVE_TAIL_FAILURES {
                result = Err(session);
                break;
            }
            // The reconnect backoff is applied between sessions and never zero.
            assert!(reconnect_backoff(failures) >= D::from_secs(1));
        }
        assert_eq!(result, Err(5));
        // A healthy session in the middle of the flapping resets the count.
        let failures = next_consecutive_failures(4, TailEndKind::Clean, false, D::from_secs(31));
        assert_eq!(failures, 0);
    }

    #[test]
    fn permanent_error_matrix() {
        for ever_worked in [false, true] {
            // Validation-type errors are permanent whatever happened before.
            for code in [
                "InvalidOperationException",
                "InvalidParameterException",
                "ResourceNotFoundException",
                "ValidationException",
            ] {
                for status in [None, Some(400), Some(404)] {
                    assert!(is_permanent_error_code(Some(code), status, ever_worked), "{code}");
                }
                assert!(
                    !is_permanent_error_code(Some(code), Some(500), ever_worked),
                    "{code}"
                );
            }
            // Retryable: expiry, clock skew, throttling, unknown codes, 5xx, no code.
            for code in [
                "ExpiredTokenException",
                "RequestExpired",
                "InvalidSignatureException",
                "SignatureDoesNotMatch",
                "ThrottlingException",
                "LimitExceededException",
                "Whatever",
            ] {
                for status in [None, Some(400), Some(403), Some(429), Some(500)] {
                    assert!(
                        !is_permanent_error_code(Some(code), status, ever_worked),
                        "{code}"
                    );
                }
            }
            assert!(!is_permanent_error_code(None, Some(400), ever_worked));
            assert!(!is_permanent_error_code(None, None, ever_worked));
            assert!(!is_permanent_error_code(
                Some("AccessDeniedException"),
                Some(500),
                ever_worked
            ));
            assert!(!is_permanent_error_code(
                Some("ValidationException"),
                Some(401),
                ever_worked
            ));
        }
        // Authorization errors are permanent only if the tail never worked.
        for code in [
            "AccessDeniedException",
            "AccessDenied",
            "UnrecognizedClientException",
            "InvalidClientTokenId",
        ] {
            for status in [None, Some(400), Some(403)] {
                assert!(is_permanent_error_code(Some(code), status, false), "{code}");
                assert!(!is_permanent_error_code(Some(code), status, true), "{code}");
            }
        }
    }

    #[test]
    fn permanent_error_classification() {
        use aws_sdk_cloudwatchlogs::operation::start_live_tail::StartLiveTailError as E;
        use aws_sdk_cloudwatchlogs::types::error as te;
        let access_denied = E::AccessDeniedException(te::AccessDeniedException::builder().build());
        assert!(is_permanent_start_live_tail_error(&access_denied, None, false));
        assert!(!is_permanent_start_live_tail_error(&access_denied, None, true));
        for ever_worked in [false, true] {
            assert!(is_permanent_start_live_tail_error(
                &E::InvalidParameterException(te::InvalidParameterException::builder().build()),
                Some(400),
                ever_worked
            ));
            assert!(is_permanent_start_live_tail_error(
                &E::InvalidOperationException(te::InvalidOperationException::builder().build()),
                Some(400),
                ever_worked
            ));
            assert!(is_permanent_start_live_tail_error(
                &E::ResourceNotFoundException(te::ResourceNotFoundException::builder().build()),
                Some(400),
                ever_worked
            ));
            // Limit exceeded and stream errors are retryable.
            assert!(!is_permanent_start_live_tail_error(
                &E::LimitExceededException(te::LimitExceededException::builder().build()),
                Some(400),
                ever_worked
            ));
            assert!(!is_permanent_start_live_tail_error(
                &E::SessionStreamingException(te::SessionStreamingException::builder().build()),
                None,
                ever_worked
            ));
            // Unmodeled errors are decided by code and status.
            let unhandled = |code: &str| {
                E::generic(
                    aws_sdk_cloudwatchlogs::error::ErrorMetadata::builder()
                        .code(code)
                        .build(),
                )
            };
            assert!(is_permanent_start_live_tail_error(
                &unhandled("ValidationException"),
                Some(400),
                ever_worked
            ));
            assert!(!is_permanent_start_live_tail_error(
                &unhandled("UnauthorizedException"),
                Some(401),
                ever_worked
            ));
            assert!(!is_permanent_start_live_tail_error(
                &unhandled("ExpiredTokenException"),
                Some(400),
                ever_worked
            ));
            assert!(!is_permanent_start_live_tail_error(
                &unhandled("ThrottlingException"),
                Some(400),
                ever_worked
            ));
            assert!(!is_permanent_start_live_tail_error(
                &unhandled("Whatever"),
                Some(500),
                ever_worked
            ));
            assert!(!is_permanent_start_live_tail_error(
                &unhandled("Whatever"),
                None,
                ever_worked
            ));
        }
        let unrecognized = E::generic(
            aws_sdk_cloudwatchlogs::error::ErrorMetadata::builder()
                .code("UnrecognizedClientException")
                .build(),
        );
        assert!(is_permanent_start_live_tail_error(
            &unrecognized,
            Some(403),
            false
        ));
        assert!(!is_permanent_start_live_tail_error(
            &unrecognized,
            Some(403),
            true
        ));
    }

    #[test]
    fn exact_name_filtering() {
        let arn = |n: &str| format!("arn:aws:logs:r:1:log-group:{}", n);
        let (a, ab, abc) = (arn("a"), arn("ab"), arn("abc"));
        let candidates = vec![
            (Some("ab"), Some(ab.as_str()), None),
            (Some("abc"), Some(abc.as_str()), None),
            (None, Some("x"), None),
            (Some("a"), None, Some("arn:aws:logs:r:1:log-group:a:*")),
        ];
        // Longer names sharing the prefix are skipped; the legacy `arn` is normalized.
        assert_eq!(
            find_exact_log_group("a", candidates.clone()),
            Some(("a".to_string(), a.clone()))
        );
        assert_eq!(
            find_exact_log_group("ab", candidates.clone()),
            Some(("ab".to_string(), ab.clone()))
        );
        assert_eq!(find_exact_log_group("abcd", candidates.clone()), None);
        assert_eq!(find_exact_log_group("A", candidates), None);
        // An exact name without any ARN is not usable.
        assert_eq!(find_exact_log_group("a", vec![(Some("a"), None, None)]), None);
    }
    #[test]
    fn error_chain_includes_sources() {
        #[derive(thiserror::Error, Debug)]
        #[error("outer")]
        struct Outer(#[source] Inner);
        #[derive(thiserror::Error, Debug)]
        #[error("inner cause")]
        struct Inner;
        let msg = error_chain(&Outer(Inner));
        assert!(msg.contains("outer") && msg.contains("inner cause"), "{}", msg);
    }
}
