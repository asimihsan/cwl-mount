/*
 * Copyright Kitten Cat LLC. All Rights Reserved.
 * SPDX-License-Identifier: Apache-2.0.
 */

#[macro_use]
extern crate derivative;

use std::future::Future;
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

    #[error("failed to get log events for log group {log_group_name}")]
    LogGroupFetchFailed {
        log_group_name: String,
        #[source]
        source: Box<CloudWatchLogsError>,
    },

    #[error("the task fetching log events for log group {log_group_name} did not complete: {reason}")]
    FetchTaskFailed { log_group_name: String, reason: String },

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
    /// When the value was stored. The entry expires `ttl` after this, see `is_expired`.
    pub inserted_at: std::time::Instant,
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

/// The default time to live of an entry of the logs display cache.
pub const DEFAULT_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(15 * 60);

/// The longest accepted time to live, 10 years. Larger values are rejected so a typo cannot overflow.
pub const MAX_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(3650 * 24 * 60 * 60);

/// Parse a cache time to live: a non negative integer number of seconds (`900`) or an integer followed by
/// one lowercase suffix: `s` seconds, `m` minutes, `h` hours, `d` days (`30s`, `15m`, `2h`, `1d`).
/// `0` (with or without a suffix) is valid and means the cache is disabled. Whitespace, signs, decimals,
/// uppercase suffixes, other suffixes and an empty string are errors, as is anything above `MAX_CACHE_TTL`.
pub fn parse_cache_ttl(value: &str) -> Result<std::time::Duration, String> {
    let invalid = || {
        format!(
            "'{}' isn't a valid cache time to live; use seconds or a number with a suffix s, m, h or d, e.g. 900, 30s, 15m, 2h, 1d",
            value
        )
    };
    let (digits, seconds_per_unit) = match value.as_bytes().last() {
        None => return Err(invalid()),
        Some(b's') => (&value[..value.len() - 1], 1u64),
        Some(b'm') => (&value[..value.len() - 1], 60),
        Some(b'h') => (&value[..value.len() - 1], 60 * 60),
        Some(b'd') => (&value[..value.len() - 1], 24 * 60 * 60),
        Some(_) => (value, 1),
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid());
    }
    let seconds = digits
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(seconds_per_unit))
        .ok_or_else(|| format!("'{}' is too large for a cache time to live", value))?;
    let ttl = std::time::Duration::from_secs(seconds);
    if ttl > MAX_CACHE_TTL {
        return Err(format!(
            "'{}' is too large for a cache time to live; the maximum is 3650d",
            value
        ));
    }
    Ok(ttl)
}

/// Whether a cache entry stored at `inserted_at` is expired at `now`: a flat time to live from insertion.
/// Exactly `ttl` old is expired.
fn is_expired(inserted_at: std::time::Instant, now: std::time::Instant, ttl: std::time::Duration) -> bool {
    now.saturating_duration_since(inserted_at) >= ttl
}

/// A zero time to live disables the cache, like `CachePolicy::Bypass`.
fn should_read_cache(policy: CachePolicy, ttl: std::time::Duration) -> bool {
    policy == CachePolicy::UseCache && !ttl.is_zero()
}

fn should_write_cache(
    policy: CachePolicy,
    ttl: std::time::Duration,
    cache_key: &CacheKey,
    now: DateTime<Utc>,
) -> bool {
    policy == CachePolicy::UseCache && !ttl.is_zero() && is_cacheable(cache_key, now)
}

/// The result of looking a key up in the logs display cache.
#[derive(Debug, Eq, PartialEq)]
enum CacheLookup {
    /// A fresh entry.
    Hit(Bytes),
    /// An entry existed but was `ttl` old or older; it has been removed from the cache.
    Expired,
    /// No entry, or the policy or ttl say the cache is not read.
    Miss,
}

/// Look `key` up at time `now`. Nothing is read when `should_read_cache` is false. An expired entry is
/// removed (lazily, there is no background sweep) so the caller's fresh result is stored with a new
/// `inserted_at`.
fn cache_lookup(
    cache: &mut LruCache<CacheKey, CacheValue>,
    policy: CachePolicy,
    key: &CacheKey,
    now: std::time::Instant,
    ttl: std::time::Duration,
) -> CacheLookup {
    if !should_read_cache(policy, ttl) {
        return CacheLookup::Miss;
    }
    match cache.get(key) {
        Some(value) if !is_expired(value.inserted_at, now, ttl) => {
            CacheLookup::Hit(value.data_to_display.clone())
        }
        Some(value) => {
            debug!(
                "cache entry expired after {:?} (ttl {:?}), fetching fresh data. cache_key: {:?}",
                now.saturating_duration_since(value.inserted_at),
                ttl,
                key
            );
            cache.pop(key);
            CacheLookup::Expired
        }
        None => CacheLookup::Miss,
    }
}

/// Store `data` for `key` stamped `now` if `should_write_cache` allows it. Returns whether it was stored.
fn cache_store(
    cache: &mut LruCache<CacheKey, CacheValue>,
    policy: CachePolicy,
    key: CacheKey,
    data: Bytes,
    now: std::time::Instant,
    ttl: std::time::Duration,
    utc_now: DateTime<Utc>,
) -> bool {
    if !should_write_cache(policy, ttl, &key, utc_now) {
        return false;
    }
    cache.put(
        key,
        CacheValue {
            data_to_display: data,
            inserted_at: now,
        },
    );
    true
}

/// Turn the outcome of one spawned per-log-group fetch task into a result, naming the log group in the
/// error: a failed fetch becomes `LogGroupFetchFailed` and a panicked or cancelled task `FetchTaskFailed`.
fn fetch_task_result<T>(
    log_group_name: &str,
    joined: Result<Result<T, CloudWatchLogsError>, tokio::task::JoinError>,
) -> Result<T, CloudWatchLogsError> {
    match joined {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(source)) => Err(CloudWatchLogsError::LogGroupFetchFailed {
            log_group_name: log_group_name.to_string(),
            source: Box::new(source),
        }),
        Err(join_error) => Err(CloudWatchLogsError::FetchTaskFailed {
            log_group_name: log_group_name.to_string(),
            reason: join_error_reason(&join_error),
        }),
    }
}

/// Reason text for a task that did not complete. Starts with a stable prefix: `task panicked` or
/// `task was cancelled` (anything else is `task failed`), followed by tokio's description for panics.
fn join_error_reason(join_error: &tokio::task::JoinError) -> String {
    if join_error.is_panic() {
        format!("task panicked: {}", join_error)
    } else if join_error.is_cancelled() {
        "task was cancelled".to_string()
    } else {
        format!("task failed: {}", join_error)
    }
}

/// Aborts the spawned fetch tasks when dropped, so a failure of one (or cancellation of the caller)
/// does not leave the others running. Aborting a finished task does nothing.
struct AbortOnDrop<T>(Vec<JoinHandle<T>>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        for handle in &self.0 {
            handle.abort();
        }
    }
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
    cache_ttl: std::time::Duration,
) -> Result<Bytes, CloudWatchLogsError> {
    let list_cwl = Arc::clone(&cwl);
    get_logs_to_display_with(
        log_group_name_matcher,
        start_time,
        end_time,
        formatter,
        cache,
        cache_policy,
        cache_ttl,
        move || async move { list_cwl.get_log_group_names().await },
        move |log_group_name| {
            let cwl = Arc::clone(&cwl);
            async move {
                cwl.get_log_events(log_group_name, Some(start_time), Some(end_time), None)
                    .await
            }
        },
    )
    .await
}

/// The body of `get_logs_to_display` with the CloudWatch Logs calls injected: `list_log_groups` returns
/// all log group names (called only on a cache miss, after the lookup) and `fetch` returns the events of
/// one log group (run in its own spawned task).
async fn get_logs_to_display_with<L, LFut, F, Fut>(
    log_group_name_matcher: LogGroupNameMatcher,
    start_time: DateTime<Utc>,
    end_time: DateTime<Utc>,
    formatter: format_cwl_log_event::LogFormatter,
    cache: Arc<tokio::sync::Mutex<LruCache<CacheKey, CacheValue>>>,
    cache_policy: CachePolicy,
    cache_ttl: std::time::Duration,
    list_log_groups: L,
    fetch: F,
) -> Result<Bytes, CloudWatchLogsError>
where
    L: FnOnce() -> LFut,
    LFut: Future<Output = Result<Vec<String>, CloudWatchLogsError>>,
    F: Fn(String) -> Fut + Clone + Send + 'static,
    Fut: Future<Output = Result<Vec<FilteredLogEvent>, CloudWatchLogsError>> + Send + 'static,
{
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
    // The lock is only held for the lookup here and for the store below, never across the fetch. With a
    // zero ttl or `Bypass` the cache is not touched and the lock is not taken.
    if should_read_cache(cache_policy, cache_ttl) {
        let mut cache = cache.lock().await;
        if let CacheLookup::Hit(data) = cache_lookup(
            &mut cache,
            cache_policy,
            &cache_key,
            std::time::Instant::now(),
            cache_ttl,
        ) {
            return Ok(data);
        }
    }
    let log_group_names: Vec<String> = list_log_groups()
        .await?
        .into_iter()
        .filter(|log_group_name| log_group_name_matcher.is_match(log_group_name))
        .collect();
    let mut handles = AbortOnDrop(vec![]);
    for log_group_name in log_group_names.iter().cloned() {
        let fetch = fetch.clone();
        let handle: JoinHandle<Result<Vec<FilteredLogEvent>, CloudWatchLogsError>> =
            tokio::spawn(async move {
                debug!(
                    "get_logs_to_display spawning to get logs for log_group_name {}",
                    log_group_name
                );
                fetch(log_group_name).await
            });
        handles.0.push(handle);
    }
    // The first failure returns here; dropping `handles` then aborts the other tasks. Nothing is cached.
    let fetches = handles
        .0
        .iter_mut()
        .zip(log_group_names.iter())
        .map(|(handle, name)| async move { fetch_task_result(name, handle.await) });
    let mut logs: Vec<FilteredLogEvent> = try_join_all(fetches).await?.into_iter().flatten().collect();
    logs.sort_by_key(|l| l.timestamp);

    trace!("logs: {:?}", logs);
    let data: Bytes = logs
        .into_iter()
        .map(|log| formatter.format(log))
        .collect::<Vec<String>>()
        .join("\n")
        .into();
    let utc_now = Utc::now();
    if should_write_cache(cache_policy, cache_ttl, &cache_key, utc_now) {
        let mut cache = cache.lock().await;
        cache_store(
            &mut cache,
            cache_policy,
            cache_key,
            data.clone(),
            std::time::Instant::now(),
            cache_ttl,
            utc_now,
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
    /// Time to live of the entries of `logs_display_cache`; zero disables the cache.
    cache_ttl: std::time::Duration,
}

impl CloudWatchLogsActor {
    fn new(cwl: CloudWatchLogsImpl, cache_ttl: std::time::Duration) -> Self {
        let cache_capacity = Duration::hours(1).num_minutes() as usize;
        CloudWatchLogsActor {
            cwl: Arc::new(cwl),
            logs_display_cache: Arc::new(tokio::sync::Mutex::new(LruCache::new(cache_capacity))),
            cache_ttl,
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
                let result = get_logs_to_display(
                    matcher,
                    start_time,
                    end_time,
                    formatter,
                    cwl,
                    cache,
                    cache_policy,
                    self.cache_ttl,
                )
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
    /// `cache_ttl` is how long an entry of the logs display cache is used after it was stored; zero disables
    /// the cache. See `DEFAULT_CACHE_TTL` and `parse_cache_ttl`.
    pub fn new(cwl: CloudWatchLogsImpl, cache_ttl: std::time::Duration) -> Self {
        let (sender, receiver) = mpsc::channel(4);
        let actor = Arc::new(CloudWatchLogsActor::new(cwl, cache_ttl));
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

    const TTL: std::time::Duration = std::time::Duration::from_secs(900);

    #[test]
    fn use_cache_policy_reads_and_writes_old_ranges_only() {
        let now = Utc.ymd(2024, 1, 1).and_hms(12, 0, 0);
        let old = cache_key_ending_at(now - Duration::hours(1));
        let recent = cache_key_ending_at(now - Duration::minutes(5));
        assert!(should_read_cache(CachePolicy::UseCache, TTL));
        assert!(should_write_cache(CachePolicy::UseCache, TTL, &old, now));
        assert!(!should_write_cache(CachePolicy::UseCache, TTL, &recent, now));
        // The smallest non zero ttl still enables the cache.
        let one_ns = std::time::Duration::from_nanos(1);
        assert!(should_read_cache(CachePolicy::UseCache, one_ns));
        assert!(should_write_cache(CachePolicy::UseCache, one_ns, &old, now));
    }

    #[test]
    fn bypass_policy_never_reads_or_writes() {
        let now = Utc.ymd(2024, 1, 1).and_hms(12, 0, 0);
        let old = cache_key_ending_at(now - Duration::days(30));
        let recent = cache_key_ending_at(now);
        for ttl in [TTL, std::time::Duration::ZERO] {
            assert!(!should_read_cache(CachePolicy::Bypass, ttl));
            assert!(!should_write_cache(CachePolicy::Bypass, ttl, &old, now));
            assert!(!should_write_cache(CachePolicy::Bypass, ttl, &recent, now));
        }
    }

    #[test]
    fn zero_ttl_never_reads_or_writes() {
        let now = Utc.ymd(2024, 1, 1).and_hms(12, 0, 0);
        let old = cache_key_ending_at(now - Duration::days(30));
        let zero = std::time::Duration::ZERO;
        assert!(!should_read_cache(CachePolicy::UseCache, zero));
        assert!(!should_write_cache(CachePolicy::UseCache, zero, &old, now));
    }

    const NS: std::time::Duration = std::time::Duration::from_nanos(1);

    fn old_key(n: i64) -> (CacheKey, DateTime<Utc>) {
        let utc_now = Utc.ymd(2024, 1, 1).and_hms(12, 0, 0);
        (
            cache_key_ending_at(utc_now - Duration::hours(1) - Duration::minutes(n)),
            utc_now,
        )
    }

    fn data(s: &'static str) -> Bytes {
        Bytes::from_static(s.as_bytes())
    }

    fn store(
        cache: &mut LruCache<CacheKey, CacheValue>,
        key: &CacheKey,
        utc_now: DateTime<Utc>,
        d: &'static str,
        at: std::time::Instant,
    ) -> bool {
        cache_store(
            cache,
            CachePolicy::UseCache,
            key.clone(),
            data(d),
            at,
            TTL,
            utc_now,
        )
    }

    fn lookup(
        cache: &mut LruCache<CacheKey, CacheValue>,
        key: &CacheKey,
        now: std::time::Instant,
    ) -> CacheLookup {
        cache_lookup(cache, CachePolicy::UseCache, key, now, TTL)
    }

    #[test]
    fn cache_lookup_misses_on_empty_cache() {
        let (key, _) = old_key(0);
        let mut cache = LruCache::new(4);
        assert_eq!(
            lookup(&mut cache, &key, std::time::Instant::now()),
            CacheLookup::Miss
        );
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn cache_lookup_hits_while_younger_than_ttl_and_does_not_extend_it() {
        let (key, utc_now) = old_key(0);
        let base = std::time::Instant::now();
        let mut cache = LruCache::new(4);
        assert!(store(&mut cache, &key, utc_now, "a", base));
        assert_eq!(lookup(&mut cache, &key, base), CacheLookup::Hit(data("a")));
        assert_eq!(
            lookup(&mut cache, &key, base + TTL / 2),
            CacheLookup::Hit(data("a"))
        );
        // One nanosecond younger than the ttl is still a hit.
        assert_eq!(
            lookup(&mut cache, &key, base + TTL - NS),
            CacheLookup::Hit(data("a"))
        );
        // The earlier reads did not refresh `inserted_at`: expiry is still measured from the store.
        assert_eq!(lookup(&mut cache, &key, base + TTL), CacheLookup::Expired);
    }

    #[test]
    fn cache_lookup_expires_at_exactly_ttl_and_removes_the_entry() {
        let (key, utc_now) = old_key(0);
        let base = std::time::Instant::now();
        let mut cache = LruCache::new(4);
        assert!(store(&mut cache, &key, utc_now, "a", base));
        assert_eq!(lookup(&mut cache, &key, base + TTL), CacheLookup::Expired);
        assert_eq!(cache.len(), 0);
        assert!(!cache.contains(&key));
        // Afterwards it is a plain miss, even at an earlier clock reading.
        assert_eq!(lookup(&mut cache, &key, base), CacheLookup::Miss);
    }

    #[test]
    fn reinsert_after_expiry_resets_inserted_at() {
        let (key, utc_now) = old_key(0);
        let base = std::time::Instant::now();
        let mut cache = LruCache::new(4);
        assert!(store(&mut cache, &key, utc_now, "old", base));
        let reinsert = base + TTL + std::time::Duration::from_secs(60);
        assert_eq!(lookup(&mut cache, &key, reinsert), CacheLookup::Expired);
        assert!(store(&mut cache, &key, utc_now, "new", reinsert));
        assert_eq!(
            lookup(&mut cache, &key, reinsert + TTL - NS),
            CacheLookup::Hit(data("new"))
        );
        assert_eq!(lookup(&mut cache, &key, reinsert + TTL), CacheLookup::Expired);
    }

    #[test]
    fn storing_over_a_live_entry_replaces_data_and_age() {
        let (key, utc_now) = old_key(0);
        let base = std::time::Instant::now();
        let mut cache = LruCache::new(4);
        assert!(store(&mut cache, &key, utc_now, "one", base));
        assert!(store(&mut cache, &key, utc_now, "two", base + TTL / 2));
        assert_eq!(cache.len(), 1);
        assert_eq!(
            lookup(&mut cache, &key, base + TTL / 2 + TTL - NS),
            CacheLookup::Hit(data("two"))
        );
    }

    #[test]
    fn zero_ttl_never_touches_the_cache() {
        let (key, utc_now) = old_key(0);
        let base = std::time::Instant::now();
        let zero = std::time::Duration::ZERO;
        let mut cache = LruCache::new(4);
        // Nothing is stored with a zero ttl.
        assert!(!cache_store(
            &mut cache,
            CachePolicy::UseCache,
            key.clone(),
            data("a"),
            base,
            zero,
            utc_now
        ));
        assert_eq!(cache.len(), 0);
        // An entry that is present is neither returned nor removed.
        assert!(store(&mut cache, &key, utc_now, "a", base));
        assert_eq!(
            cache_lookup(&mut cache, CachePolicy::UseCache, &key, base, zero),
            CacheLookup::Miss
        );
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn bypass_never_reads_or_writes_the_cache() {
        let (key, utc_now) = old_key(0);
        let base = std::time::Instant::now();
        let mut cache = LruCache::new(4);
        assert!(!cache_store(
            &mut cache,
            CachePolicy::Bypass,
            key.clone(),
            data("a"),
            base,
            TTL,
            utc_now
        ));
        assert_eq!(cache.len(), 0);
        assert!(store(&mut cache, &key, utc_now, "a", base));
        assert_eq!(
            cache_lookup(&mut cache, CachePolicy::Bypass, &key, base, TTL),
            CacheLookup::Miss
        );
        // Not even an expired entry is popped by a bypassing read.
        assert_eq!(
            cache_lookup(&mut cache, CachePolicy::Bypass, &key, base + TTL * 2, TTL),
            CacheLookup::Miss
        );
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn recent_ranges_are_not_stored() {
        let utc_now = Utc.ymd(2024, 1, 1).and_hms(12, 0, 0);
        let base = std::time::Instant::now();
        let mut cache = LruCache::new(4);
        for minutes in [0, 1, 4, 5] {
            let key = cache_key_ending_at(utc_now - Duration::minutes(minutes));
            assert!(!store(&mut cache, &key, utc_now, "a", base), "{} min", minutes);
        }
        assert_eq!(cache.len(), 0);
        let key = cache_key_ending_at(utc_now - Duration::minutes(6));
        assert!(store(&mut cache, &key, utc_now, "a", base));
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn lru_capacity_eviction_works_with_ttl_entries() {
        let base = std::time::Instant::now();
        let mut cache = LruCache::new(2);
        let (k1, utc_now) = old_key(1);
        let (k2, _) = old_key(2);
        let (k3, _) = old_key(3);
        assert!(store(&mut cache, &k1, utc_now, "1", base));
        assert!(store(&mut cache, &k2, utc_now, "2", base));
        // Reading k1 makes k2 the least recently used.
        assert_eq!(lookup(&mut cache, &k1, base), CacheLookup::Hit(data("1")));
        assert!(store(&mut cache, &k3, utc_now, "3", base));
        assert_eq!(cache.len(), 2);
        assert_eq!(lookup(&mut cache, &k2, base), CacheLookup::Miss);
        assert_eq!(lookup(&mut cache, &k1, base), CacheLookup::Hit(data("1")));
        assert_eq!(lookup(&mut cache, &k3, base), CacheLookup::Hit(data("3")));
        // An expired entry is removed on read and frees its slot.
        assert_eq!(lookup(&mut cache, &k1, base + TTL), CacheLookup::Expired);
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn fetch_task_result_passes_success_through() {
        let r: Result<Vec<u8>, CloudWatchLogsError> = fetch_task_result("g", Ok(Ok(vec![1, 2])));
        assert_eq!(r.unwrap(), vec![1, 2]);
    }

    #[test]
    fn fetch_task_result_wraps_a_failed_fetch_and_keeps_the_cause() {
        let cause = CloudWatchLogsError::LiveTailStreamError("boom".to_string());
        let err = fetch_task_result::<()>("/aws/g", Ok(Err(cause))).unwrap_err();
        match &err {
            CloudWatchLogsError::LogGroupFetchFailed {
                log_group_name,
                source,
            } => {
                assert_eq!(log_group_name, "/aws/g");
                assert!(matches!(**source, CloudWatchLogsError::LiveTailStreamError(ref m) if m == "boom"));
            }
            other => panic!("unexpected {:?}", other),
        }
        let chain = error_chain(&err);
        assert!(chain.contains("/aws/g"), "{}", chain);
        assert!(chain.contains("boom"), "{}", chain);
    }

    #[tokio::test]
    async fn fetch_task_result_distinguishes_panicked_and_cancelled_tasks() {
        let panicked = tokio::spawn(async { panic!("task panic") }).await;
        assert!(panicked.as_ref().unwrap_err().is_panic());
        let handle = tokio::spawn(std::future::pending::<Result<(), CloudWatchLogsError>>());
        handle.abort();
        let cancelled = handle.await;
        assert!(cancelled.as_ref().unwrap_err().is_cancelled());
        for (joined, prefix) in [(panicked, "task panicked"), (cancelled, "task was cancelled")] {
            let err = fetch_task_result::<()>("g", joined).unwrap_err();
            match &err {
                CloudWatchLogsError::FetchTaskFailed {
                    log_group_name,
                    reason,
                } => {
                    assert_eq!(log_group_name, "g");
                    assert!(reason.starts_with(prefix), "{}", reason);
                }
                other => panic!("unexpected {:?}", other),
            }
            assert!(error_chain(&err).contains("g"));
        }
    }

    // ---- get_logs_to_display_with, with a fake fetcher ----

    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    type SharedCache = Arc<tokio::sync::Mutex<LruCache<CacheKey, CacheValue>>>;

    fn new_cache() -> SharedCache {
        Arc::new(tokio::sync::Mutex::new(LruCache::new(4)))
    }

    fn event(group: &str, millis: i64, message: &str) -> FilteredLogEvent {
        FilteredLogEvent::new(
            group,
            "id",
            Utc.timestamp_millis(millis),
            "stream",
            message,
            Utc.timestamp_millis(millis),
        )
    }

    fn all_groups(
        names: &[&str],
    ) -> impl FnOnce() -> std::future::Ready<Result<Vec<String>, CloudWatchLogsError>> {
        let names: Vec<String> = names.iter().map(|n| n.to_string()).collect();
        move || std::future::ready(Ok(names))
    }

    fn group_key() -> CacheKey {
        CacheKey {
            log_group_name_matcher: LogGroupNameMatcher::new(r"^g\d$"),
            formatter: format_cwl_log_event::LogFormatter::new("$message").unwrap(),
            ..old_key(0).0
        }
    }

    /// Run the function for the old range of `old_key(0)` with the matcher `^g\d$` over `names`.
    async fn run<F, Fut>(
        cache: &SharedCache,
        policy: CachePolicy,
        ttl: std::time::Duration,
        names: &[&str],
        fetch: F,
    ) -> Result<Bytes, CloudWatchLogsError>
    where
        F: Fn(String) -> Fut + Clone + Send + 'static,
        Fut: Future<Output = Result<Vec<FilteredLogEvent>, CloudWatchLogsError>> + Send + 'static,
    {
        let key = group_key();
        get_logs_to_display_with(
            key.log_group_name_matcher,
            key.time_bounds.first_event_time,
            key.time_bounds.last_event_time,
            key.formatter,
            Arc::clone(cache),
            policy,
            ttl,
            all_groups(names),
            fetch,
        )
        .await
    }

    /// A fetcher serving `events` per group (milliseconds, message), counting calls.
    fn serving(
        events: &[(&str, &[(i64, &str)])],
        calls: Arc<AtomicUsize>,
    ) -> impl Fn(String) -> std::future::Ready<Result<Vec<FilteredLogEvent>, CloudWatchLogsError>>
           + Clone
           + Send
           + 'static {
        let events: HashMap<String, Vec<(i64, String)>> = events
            .iter()
            .map(|(g, es)| {
                (
                    g.to_string(),
                    es.iter().map(|(t, m)| (*t, m.to_string())).collect(),
                )
            })
            .collect();
        move |group: String| {
            calls.fetch_add(1, Ordering::SeqCst);
            let out = events[&group].iter().map(|(t, m)| event(&group, *t, m)).collect();
            std::future::ready(Ok(out))
        }
    }

    const THREE: &[(&str, &[(i64, &str)])] = &[
        ("g1", &[(1000, "a1"), (4000, "a4")]),
        ("g2", &[(2000, "b2"), (5000, "b5")]),
        ("g3", &[(3000, "c3"), (6000, "c6")]),
    ];

    #[tokio::test]
    async fn get_logs_merges_matching_groups_by_timestamp() {
        let cache = new_cache();
        let calls = Arc::new(AtomicUsize::new(0));
        let fetch = serving(THREE, Arc::clone(&calls));
        // "other" does not match the matcher and is not fetched.
        let names = ["g1", "other", "g2", "g3"];
        let out = run(&cache, CachePolicy::UseCache, TTL, &names, fetch)
            .await
            .unwrap();
        assert_eq!(out, data("a1\nb2\nc3\na4\nb5\nc6"));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(cache.lock().await.len(), 1);
    }

    #[tokio::test]
    async fn get_logs_second_call_is_a_hit_and_does_not_fetch() {
        let cache = new_cache();
        let calls = Arc::new(AtomicUsize::new(0));
        let fetch = serving(THREE, Arc::clone(&calls));
        let names = ["g1", "g2", "g3"];
        let first = run(&cache, CachePolicy::UseCache, TTL, &names, fetch.clone())
            .await
            .unwrap();
        assert_eq!(first, data("a1\nb2\nc3\na4\nb5\nc6"));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(cache.lock().await.len(), 1);
        let second = run(&cache, CachePolicy::UseCache, TTL, &names, fetch)
            .await
            .unwrap();
        assert_eq!(second, first);
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(cache.lock().await.len(), 1);
    }

    #[tokio::test]
    async fn get_logs_cache_hit_does_not_list_log_groups() {
        let cache = new_cache();
        let calls = Arc::new(AtomicUsize::new(0));
        let fetch = serving(THREE, Arc::clone(&calls));
        let names = ["g1", "g2", "g3"];
        run(&cache, CachePolicy::UseCache, TTL, &names, fetch.clone())
            .await
            .unwrap();
        let key = group_key();
        let listed = Arc::new(AtomicBool::new(false));
        let listed2 = Arc::clone(&listed);
        let hit = get_logs_to_display_with(
            key.log_group_name_matcher,
            key.time_bounds.first_event_time,
            key.time_bounds.last_event_time,
            key.formatter,
            Arc::clone(&cache),
            CachePolicy::UseCache,
            TTL,
            move || {
                listed2.store(true, Ordering::SeqCst);
                std::future::ready(Ok(vec![]))
            },
            fetch,
        )
        .await
        .unwrap();
        assert_eq!(hit, data("a1\nb2\nc3\na4\nb5\nc6"));
        assert!(!listed.load(Ordering::SeqCst));
    }

    /// Fails for the group `bad` with a recognizable cause, serves the others.
    fn failing_for(
        bad: &'static str,
        calls: Arc<AtomicUsize>,
    ) -> impl Fn(String) -> std::future::Ready<Result<Vec<FilteredLogEvent>, CloudWatchLogsError>>
           + Clone
           + Send
           + 'static {
        move |group: String| {
            calls.fetch_add(1, Ordering::SeqCst);
            if group == bad {
                std::future::ready(Err(CloudWatchLogsError::LiveTailStreamError(
                    "root cause".to_string(),
                )))
            } else {
                std::future::ready(Ok(vec![event(&group, 1000, "ok")]))
            }
        }
    }

    #[tokio::test]
    async fn get_logs_one_failing_group_fails_the_read_and_caches_nothing() {
        let cache = new_cache();
        let calls = Arc::new(AtomicUsize::new(0));
        let names = ["g1", "g2", "g3"];
        let err = run(
            &cache,
            CachePolicy::UseCache,
            TTL,
            &names,
            failing_for("g2", Arc::clone(&calls)),
        )
        .await
        .unwrap_err();
        match &err {
            CloudWatchLogsError::LogGroupFetchFailed {
                log_group_name,
                source,
            } => {
                assert_eq!(log_group_name, "g2");
                assert!(
                    matches!(**source, CloudWatchLogsError::LiveTailStreamError(ref m) if m == "root cause")
                );
            }
            other => panic!("unexpected {:?}", other),
        }
        assert!(error_chain(&err).contains("root cause"));
        assert_eq!(cache.lock().await.len(), 0);

        // A retry with a healthy fetcher fetches every group again and stores the result.
        let calls2 = Arc::new(AtomicUsize::new(0));
        let ok = run(
            &cache,
            CachePolicy::UseCache,
            TTL,
            &names,
            serving(THREE, Arc::clone(&calls2)),
        )
        .await
        .unwrap();
        assert_eq!(ok, data("a1\nb2\nc3\na4\nb5\nc6"));
        assert_eq!(calls2.load(Ordering::SeqCst), 3);
        assert_eq!(cache.lock().await.len(), 1);
    }

    /// Sets the flag when dropped.
    struct SetOnDrop(Arc<AtomicBool>);

    impl Drop for SetOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    async fn eventually(flag: &AtomicBool) -> bool {
        for _ in 0..100 {
            if flag.load(Ordering::SeqCst) {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        flag.load(Ordering::SeqCst)
    }

    #[tokio::test]
    async fn get_logs_failure_aborts_the_sibling_fetches() {
        let cache = new_cache();
        let completed = Arc::new(AtomicBool::new(false));
        let dropped = [Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false))];
        let fetch = {
            let (completed, dropped) = (Arc::clone(&completed), dropped.clone());
            move |group: String| {
                let (completed, dropped) = (Arc::clone(&completed), dropped.clone());
                async move {
                    match group.as_str() {
                        "g1" => Err(CloudWatchLogsError::LiveTailStreamError(
                            "fast failure".to_string(),
                        )),
                        other => {
                            let i = if other == "g2" { 0 } else { 1 };
                            let _guard = SetOnDrop(Arc::clone(&dropped[i]));
                            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                            completed.store(true, Ordering::SeqCst);
                            Ok(vec![])
                        }
                    }
                }
            }
        };
        let names = ["g1", "g2", "g3"];
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            run(&cache, CachePolicy::UseCache, TTL, &names, fetch),
        )
        .await
        .expect("the read must fail promptly instead of waiting for the slow groups");
        match result.unwrap_err() {
            CloudWatchLogsError::LogGroupFetchFailed { log_group_name, .. } => {
                assert_eq!(log_group_name, "g1")
            }
            other => panic!("unexpected {:?}", other),
        }
        for d in &dropped {
            assert!(eventually(d).await, "a sibling fetch was not aborted");
        }
        assert!(!completed.load(Ordering::SeqCst));
        assert_eq!(cache.lock().await.len(), 0);
    }

    #[tokio::test]
    async fn get_logs_panicking_fetch_is_an_error_not_a_panic_and_caches_nothing() {
        let cache = new_cache();
        let fetch = |group: String| async move {
            if group == "g2" {
                panic!("fetcher panic (expected in this test)");
            }
            Ok(vec![event(&group, 1000, "ok")])
        };
        let names = ["g1", "g2", "g3"];
        match run(&cache, CachePolicy::UseCache, TTL, &names, fetch)
            .await
            .unwrap_err()
        {
            CloudWatchLogsError::FetchTaskFailed {
                log_group_name,
                reason,
            } => {
                assert_eq!(log_group_name, "g2");
                assert!(reason.starts_with("task panicked"), "{}", reason);
            }
            other => panic!("unexpected {:?}", other),
        }
        assert_eq!(cache.lock().await.len(), 0);
    }

    #[tokio::test]
    async fn get_logs_zero_ttl_and_bypass_always_fetch_and_never_touch_the_cache() {
        let names = ["g1", "g2", "g3"];
        for (policy, ttl) in [
            (CachePolicy::UseCache, std::time::Duration::ZERO),
            (CachePolicy::Bypass, TTL),
            (CachePolicy::Bypass, std::time::Duration::ZERO),
        ] {
            let cache = new_cache();
            let calls = Arc::new(AtomicUsize::new(0));
            let fetch = serving(THREE, Arc::clone(&calls));
            for round in 1..=2 {
                let out = run(&cache, policy, ttl, &names, fetch.clone()).await.unwrap();
                assert_eq!(out, data("a1\nb2\nc3\na4\nb5\nc6"));
                assert_eq!(calls.load(Ordering::SeqCst), 3 * round, "{:?} {:?}", policy, ttl);
                assert_eq!(cache.lock().await.len(), 0);
            }
            // The lock is never taken: holding it does not block the call.
            let guard = cache.lock().await;
            let out = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                run(&cache, policy, ttl, &names, fetch.clone()),
            )
            .await
            .expect("must not wait for the cache lock");
            assert!(out.is_ok());
            drop(guard);
        }
    }

    #[tokio::test]
    async fn get_logs_does_not_hold_the_cache_lock_while_fetching() {
        let cache = new_cache();
        let cache2 = Arc::clone(&cache);
        let fetch = move |group: String| {
            let cache = Arc::clone(&cache2);
            async move {
                // Would deadlock (time out below) if the caller held the lock across the fetch.
                let _lock = cache.lock().await;
                Ok(vec![event(&group, 1000, "ok")])
            }
        };
        let names = ["g1", "g2"];
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            run(&cache, CachePolicy::UseCache, TTL, &names, fetch),
        )
        .await
        .expect("the cache lock was held across the fetch");
        assert!(out.is_ok());
    }

    #[tokio::test]
    async fn abort_on_drop_aborts_unfinished_tasks() {
        let flag = Arc::new(AtomicBool::new(false));
        let guard_flag = Arc::clone(&flag);
        let started = Arc::new(tokio::sync::Notify::new());
        let started2 = Arc::clone(&started);
        let handle = tokio::spawn(async move {
            let _guard = SetOnDrop(guard_flag);
            started2.notify_one();
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        });
        started.notified().await;
        assert!(!flag.load(Ordering::SeqCst));
        drop(AbortOnDrop(vec![handle]));
        assert!(eventually(&flag).await, "the task was not aborted");
    }

    #[tokio::test]
    async fn abort_on_drop_after_completion_does_nothing() {
        let mut handles = AbortOnDrop(vec![tokio::spawn(async { 7 })]);
        assert_eq!((&mut handles.0[0]).await.unwrap(), 7);
        drop(handles);
        drop(AbortOnDrop::<()>(vec![]));
    }

    #[test]
    fn entry_at_exactly_ttl_is_expired_and_one_nanosecond_younger_is_fresh() {
        let inserted_at = std::time::Instant::now();
        let ns = std::time::Duration::from_nanos(1);
        assert!(!is_expired(inserted_at, inserted_at, TTL));
        assert!(!is_expired(inserted_at, inserted_at + TTL - ns, TTL));
        assert!(is_expired(inserted_at, inserted_at + TTL, TTL));
        assert!(is_expired(inserted_at, inserted_at + TTL + ns, TTL));
        assert!(is_expired(inserted_at, inserted_at + TTL * 100, TTL));
        // A clock reading before the insertion (cannot happen with a monotonic clock) is age zero.
        assert!(!is_expired(inserted_at + TTL, inserted_at, TTL));
        // Zero ttl: always expired.
        assert!(is_expired(inserted_at, inserted_at, std::time::Duration::ZERO));
    }

    #[test]
    fn parse_cache_ttl_accepts_seconds_and_suffixes() {
        use std::time::Duration as D;
        assert_eq!(parse_cache_ttl("900"), Ok(D::from_secs(900)));
        assert_eq!(parse_cache_ttl("1"), Ok(D::from_secs(1)));
        assert_eq!(parse_cache_ttl("0"), Ok(D::ZERO));
        assert_eq!(parse_cache_ttl("00"), Ok(D::ZERO));
        assert_eq!(parse_cache_ttl("0s"), Ok(D::ZERO));
        assert_eq!(parse_cache_ttl("0d"), Ok(D::ZERO));
        assert_eq!(parse_cache_ttl("30s"), Ok(D::from_secs(30)));
        assert_eq!(parse_cache_ttl("15m"), Ok(D::from_secs(900)));
        assert_eq!(parse_cache_ttl("2h"), Ok(D::from_secs(7200)));
        assert_eq!(parse_cache_ttl("1d"), Ok(D::from_secs(86400)));
        assert_eq!(parse_cache_ttl("365d"), Ok(D::from_secs(365 * 86400)));
        assert_eq!(parse_cache_ttl("0015m"), Ok(D::from_secs(900)));
        assert_eq!(parse_cache_ttl("3650d"), Ok(MAX_CACHE_TTL));
        assert_eq!(DEFAULT_CACHE_TTL, parse_cache_ttl("15m").unwrap());
    }

    #[test]
    fn parse_cache_ttl_rejects_malformed_values() {
        for bad in [
            "", "s", "m", "h", "d", "-1", "-1s", "+5", "+5m", "1.5", "1.5h", "1e3", "1 5", " 15m", "15m ",
            " 900", "900 ", "\n900", "15M", "2H", "30S", "1D", "15min", "15ms", "1w", "1y", "15x", "m15",
            "1m1s", "１５", "0x10", "--5", "∞", "never", "off",
        ] {
            assert!(parse_cache_ttl(bad).is_err(), "{:?} must be rejected", bad);
        }
    }

    #[test]
    fn parse_cache_ttl_rejects_overflow_and_values_above_the_maximum() {
        assert!(parse_cache_ttl("99999999999d").is_err());
        assert!(parse_cache_ttl("18446744073709551615").is_err()); // u64::MAX seconds
        assert!(parse_cache_ttl("18446744073709551616").is_err()); // does not fit u64
        assert!(parse_cache_ttl("18446744073709551615d").is_err()); // multiplication overflows
        assert!(parse_cache_ttl("999999999999999999999999").is_err());
        assert!(parse_cache_ttl("3651d").is_err());
        assert!(parse_cache_ttl("87601h").is_err());
        assert!(parse_cache_ttl("5256001m").is_err());
        assert!(parse_cache_ttl("315360001").is_err());
        assert!(parse_cache_ttl("3650d").is_ok());
        assert!(parse_cache_ttl("87600h").is_ok());
        assert!(parse_cache_ttl("315360000").is_ok());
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
