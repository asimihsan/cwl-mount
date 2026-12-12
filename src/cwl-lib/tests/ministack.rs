//! Integration tests that run the real `cwl-lib` code paths against Ministack, a local AWS emulator.
//!
//! They never run in a plain `cargo test`: every test is `#[ignore]`d. Run them with
//! `scripts/ministack-test.sh` (or `mise run test-ministack`), which starts a pinned Ministack container,
//! exports the environment below and runs `cargo test -- --ignored`. To use your own Ministack instead:
//!
//! ```text
//! export CWL_MOUNT_MINISTACK_ENDPOINT=http://127.0.0.1:4566
//! export AWS_ENDPOINT_URL=$CWL_MOUNT_MINISTACK_ENDPOINT
//! export AWS_ACCESS_KEY_ID=test AWS_SECRET_ACCESS_KEY=test
//! export AWS_CONFIG_FILE=/dev/null AWS_SHARED_CREDENTIALS_FILE=/dev/null
//! cargo test -p cwl-lib --test ministack -- --ignored
//! ```
//!
//! `CloudWatchLogsImpl::new` picks the endpoint up from `AWS_ENDPOINT_URL`, so production code is unchanged.
//! `ministack_endpoint` refuses to run unless the endpoint is `http://localhost|127.0.0.1|[::1][:port]`, the
//! credentials are the dummy `test`/`test`, `AWS_PROFILE` is unset and `AWS_CONFIG_FILE` and
//! `AWS_SHARED_CREDENTIALS_FILE` are unset or `/dev/null` (see `tests/common/mod.rs`, whose parser tests run
//! offline), so these tests cannot reach real AWS. Set the last three as `scripts/ministack-test.sh` does.
//!
//! Live tail (`StartLiveTail`) is deliberately not tested: see `scripts/ministack-test.sh` and the README.

mod common;

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use aws_config::{BehaviorVersion, Region};
use aws_sdk_cloudwatchlogs::Client;
use aws_sdk_cloudwatchlogs::types::InputLogEvent;
use cwl_lib::{CachePolicy, CloudWatchLogsActorHandle, CloudWatchLogsError, CloudWatchLogsImpl};
use format_cwl_log_event::LogFormatter;
use jiff::Timestamp;

const REGION: &str = "us-east-1";
const MINUTE_MS: i64 = 60_000;

/// The Ministack endpoint, after checking that nothing here can talk to real AWS. Panics if unsafe.
fn ministack_endpoint() -> String {
    // Parses the endpoint strictly (http, loopback host only) and checks the AWS profile and config file variables.
    let (endpoint, _) = common::checked_endpoint();
    // The SDK reads these from the environment; they must all point at Ministack.
    assert_eq!(
        std::env::var("AWS_ENDPOINT_URL").as_deref(),
        Ok(endpoint.as_str()),
        "AWS_ENDPOINT_URL must equal CWL_MOUNT_MINISTACK_ENDPOINT"
    );
    if let Ok(service) = std::env::var("AWS_ENDPOINT_URL_CLOUDWATCH_LOGS") {
        assert_eq!(
            service, endpoint,
            "AWS_ENDPOINT_URL_CLOUDWATCH_LOGS must point at Ministack"
        );
    }
    assert_eq!(
        std::env::var("AWS_ACCESS_KEY_ID").as_deref(),
        Ok("test"),
        "refusing to run with anything but the dummy access key id 'test'"
    );
    assert_eq!(
        std::env::var("AWS_SECRET_ACCESS_KEY").as_deref(),
        Ok("test"),
        "refusing to run with anything but the dummy secret access key 'test'"
    );
    endpoint
}

/// An SDK client for set up and clean up, with the endpoint set explicitly rather than through the environment.
async fn setup_client(endpoint: &str) -> Client {
    let config = aws_config::defaults(BehaviorVersion::latest())
        .region(Region::new(REGION))
        .endpoint_url(endpoint)
        .load()
        .await;
    Client::new(&config)
}

/// The code under test, built exactly like production does (endpoint from the environment).
async fn new_cwl() -> CloudWatchLogsImpl {
    ministack_endpoint();
    CloudWatchLogsImpl::new(1000, Some(REGION)).await
}

fn now_ms() -> i64 {
    Timestamp::now().as_millisecond()
}

fn ts(ms: i64) -> Timestamp {
    Timestamp::from_millisecond(ms).unwrap()
}

/// A log group that is deleted when the guard is dropped, also when the test fails.
struct TestGroup {
    name: String,
    endpoint: String,
    client: Client,
}

impl TestGroup {
    /// Create a log group with a name that is unique across runs and tests: `cwl-mount-it-<pid>-<time>-<n>-<label>`.
    async fn create(label: &str) -> Self {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let name = format!(
            "cwl-mount-it-{}-{:x}-{}-{}",
            std::process::id(),
            nanos,
            COUNTER.fetch_add(1, Ordering::Relaxed),
            label
        );
        Self::create_named(name).await
    }

    /// Create a log group with exactly this name (derived from the name of another `TestGroup`, so it is unique
    /// too). It is deleted on drop like any other, so a failing assertion cannot leak it.
    async fn create_named(name: String) -> Self {
        let endpoint = ministack_endpoint();
        let client = setup_client(&endpoint).await;
        client
            .create_log_group()
            .log_group_name(&name)
            .send()
            .await
            .unwrap();
        TestGroup {
            name,
            endpoint,
            client,
        }
    }

    /// Create a stream and put the `(timestamp in ms, message)` events, which must be in time order, in
    /// batches of at most 10,000 events (the PutLogEvents limit).
    async fn put(&self, stream: &str, events: &[(i64, String)]) {
        let _ = self
            .client
            .create_log_stream()
            .log_group_name(&self.name)
            .log_stream_name(stream)
            .send()
            .await; // Already exists is fine.
        for batch in events.chunks(10_000) {
            let batch: Vec<InputLogEvent> = batch
                .iter()
                .map(|(ms, message)| {
                    InputLogEvent::builder()
                        .timestamp(*ms)
                        .message(message)
                        .build()
                        .unwrap()
                })
                .collect();
            self.client
                .put_log_events()
                .log_group_name(&self.name)
                .log_stream_name(stream)
                .set_log_events(Some(batch))
                .send()
                .await
                .unwrap();
        }
    }

    async fn put_one(&self, stream: &str, ms: i64, message: &str) {
        self.put(stream, &[(ms, message.to_string())]).await;
    }

    async fn delete(&self) {
        self.client
            .delete_log_group()
            .log_group_name(&self.name)
            .send()
            .await
            .unwrap();
    }
}

impl Drop for TestGroup {
    /// Delete the group. Runs on a new thread with its own runtime so it also works while a test panics.
    fn drop(&mut self) {
        let name = self.name.clone();
        let endpoint = self.endpoint.clone();
        let _ = std::thread::spawn(move || {
            if let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() {
                runtime.block_on(async {
                    let client = setup_client(&endpoint).await;
                    let _ = client.delete_log_group().log_group_name(name).send().await;
                });
            }
        })
        .join();
    }
}

async fn group_exists(client: &Client, name: &str) -> bool {
    let response = client
        .describe_log_groups()
        .log_group_name_prefix(name)
        .send()
        .await
        .unwrap();
    response
        .log_groups()
        .iter()
        .any(|g| g.log_group_name() == Some(name))
}

fn message_formatter() -> LogFormatter {
    LogFormatter::new("${message}").unwrap()
}

/// Lines of a display result; an empty result has no lines.
fn lines(data: &bytes::Bytes) -> Vec<String> {
    let text = std::str::from_utf8(data).unwrap();
    if text.is_empty() {
        vec![]
    } else {
        text.split('\n').map(str::to_string).collect()
    }
}

async fn display(
    handle: &CloudWatchLogsActorHandle,
    name: &str,
    start_ms: i64,
    end_ms: i64,
    policy: CachePolicy,
) -> Vec<String> {
    let data = handle
        .get_logs_to_display(
            Some(name.to_string()),
            None,
            ts(start_ms),
            ts(end_ms),
            message_formatter(),
            policy,
        )
        .await
        .unwrap();
    lines(&data)
}

// ---------------------------------------------------------------------------------------------------------------
// Log group listing and lookup. `test_list_log_groups` used to call real AWS.
// ---------------------------------------------------------------------------------------------------------------

#[tokio::test]
#[ignore = "needs Ministack: scripts/ministack-test.sh"]
async fn test_list_log_groups() {
    let cwl = new_cwl().await;
    let a = TestGroup::create("list-a").await;
    let b = TestGroup::create("list-b").await;

    let names = cwl.get_log_group_names().await.unwrap();
    assert!(names.contains(&a.name), "{} missing from {names:?}", a.name);
    assert!(names.contains(&b.name), "{} missing from {names:?}", b.name);

    let groups = cwl.get_log_groups().await.unwrap();
    let (_, arn) = groups
        .iter()
        .find(|(name, _)| *name == a.name)
        .unwrap_or_else(|| panic!("{} missing from get_log_groups", a.name));
    assert!(
        arn.ends_with(&format!(":log-group:{}", a.name)),
        "ARN is not a bare log group ARN: {arn}"
    );
}

#[tokio::test]
#[ignore = "needs Ministack: scripts/ministack-test.sh"]
async fn exact_name_lookup_matches_only_the_exact_name() {
    let cwl = new_cwl().await;
    let prefix = TestGroup::create("exact").await;
    // Same length as `<prefix>.b` but with a letter where the dot is, and a longer name with the same prefix.
    let dotted_group = TestGroup::create_named(format!("{}.b", prefix.name)).await;
    let lookalike_group = TestGroup::create_named(format!("{}xb", prefix.name)).await;
    let (dotted, lookalike) = (dotted_group.name.clone(), lookalike_group.name.clone());
    {
        let found = cwl.get_log_groups_by_exact_name(&dotted).await.unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].0, dotted);
        assert!(
            found[0].1.ends_with(&format!(":log-group:{dotted}")),
            "{:?}",
            found[0]
        );

        let found = cwl.get_log_groups_by_exact_name(&lookalike).await.unwrap();
        assert_eq!(
            found.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
            [lookalike.as_str()]
        );

        // `prefix.name` is a prefix of both groups but is a group itself, so it matches only itself.
        let found = cwl.get_log_groups_by_exact_name(&prefix.name).await.unwrap();
        assert_eq!(
            found.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(),
            [prefix.name.as_str()]
        );

        // A mere prefix of existing groups is not a match.
        let partial = &prefix.name[..prefix.name.len() - 2];
        assert!(
            cwl.get_log_groups_by_exact_name(partial)
                .await
                .unwrap()
                .is_empty()
        );
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Reading events. `test_get_log_events` and `get_time_bounds_for_log_group` used to call real AWS.
// ---------------------------------------------------------------------------------------------------------------

#[tokio::test]
#[ignore = "needs Ministack: scripts/ministack-test.sh"]
async fn test_get_log_events() {
    let cwl = new_cwl().await;
    let group = TestGroup::create("events").await;
    let base = now_ms() - 60 * MINUTE_MS;
    // Two streams with interleaved timestamps, and one event outside the range asked for below.
    group.put_one("s1", base - 5 * MINUTE_MS, "outside-before").await;
    group
        .put("s1", &[(base + 1000, "e1".into()), (base + 3000, "e3".into())])
        .await;
    group
        .put("s2", &[(base + 2000, "e2".into()), (base + 4000, "e4".into())])
        .await;
    group.put_one("s2", base + 10 * MINUTE_MS, "outside-after").await;

    let events = cwl
        .get_log_events(
            group.name.clone(),
            Some(ts(base)),
            Some(ts(base + MINUTE_MS)),
            None,
        )
        .await
        .unwrap();
    let messages: Vec<&str> = events.iter().map(|e| e.message.as_str()).collect();
    assert_eq!(
        messages,
        ["e1", "e2", "e3", "e4"],
        "events in time order across streams"
    );
    assert!(events.iter().all(|e| e.log_group_name == group.name));
    assert_eq!(events[0].log_stream_name, "s1");
    assert_eq!(events[1].log_stream_name, "s2");
    assert_eq!(events[0].timestamp, ts(base + 1000));
    assert!(events.windows(2).all(|w| w[0].timestamp <= w[1].timestamp));

    let limited = cwl
        .get_log_events(
            group.name.clone(),
            Some(ts(base)),
            Some(ts(base + MINUTE_MS)),
            Some(2),
        )
        .await
        .unwrap();
    assert_eq!(limited.len(), 2, "limit is honoured");

    // No time bounds returns everything.
    let all = cwl
        .get_log_events(group.name.clone(), None, None, None)
        .await
        .unwrap();
    assert_eq!(all.len(), 6);
}

#[tokio::test]
#[ignore = "needs Ministack: scripts/ministack-test.sh"]
async fn get_log_events_returns_every_event_beyond_one_page() {
    let cwl = new_cwl().await;
    let group = TestGroup::create("pages").await;
    let base = now_ms() - 60 * MINUTE_MS;
    // The code asks for pages of 10,000 events; more than that forces a second request if the service pages.
    let count = 10_500usize;
    let events: Vec<(i64, String)> = (0..count).map(|i| (base + i as i64, format!("m{i}"))).collect();
    group.put("s", &events).await;

    let got = cwl
        .get_log_events(
            group.name.clone(),
            Some(ts(base)),
            Some(ts(base + count as i64)),
            None,
        )
        .await
        .unwrap();
    assert_eq!(got.len(), count);
    let ids: std::collections::HashSet<&str> = got.iter().map(|e| e.event_id.as_str()).collect();
    assert_eq!(ids.len(), count, "no event is returned twice");
    assert!(got.windows(2).all(|w| w[0].timestamp <= w[1].timestamp));
    assert_eq!(got[0].message, "m0");
    assert_eq!(got[count - 1].message, format!("m{}", count - 1));
}

#[tokio::test]
#[ignore = "needs Ministack: scripts/ministack-test.sh"]
async fn get_time_bounds_for_log_group() {
    let cwl = new_cwl().await;
    let group = TestGroup::create("bounds").await;
    assert_eq!(
        cwl.get_first_event_time_for_log_group(group.name.clone())
            .await
            .unwrap(),
        None,
        "a group without events has no first event time"
    );
    let base = now_ms() - 3 * 60 * MINUTE_MS;
    group
        .put("s", &[(base, "first".into()), (base + 5000, "second".into())])
        .await;
    assert_eq!(
        cwl.get_first_event_time_for_log_group(group.name.clone())
            .await
            .unwrap(),
        Some(ts(base))
    );
    // The same through the actor.
    let handle = CloudWatchLogsActorHandle::new(cwl, Duration::from_secs(60));
    assert_eq!(
        handle
            .get_first_event_time_for_log_group(group.name.clone())
            .await
            .unwrap(),
        Some(ts(base))
    );
}

// ---------------------------------------------------------------------------------------------------------------
// get_logs_to_display
// ---------------------------------------------------------------------------------------------------------------

#[tokio::test]
#[ignore = "needs Ministack: scripts/ministack-test.sh"]
async fn logs_to_display_merges_groups_in_timestamp_order() {
    let cwl = new_cwl().await;
    let first = TestGroup::create("merge-1").await;
    let second = TestGroup::create("merge-2").await;
    let base = now_ms() - 60 * MINUTE_MS;
    first
        .put(
            "a",
            &[(base + 1000, "g1-a1".into()), (base + 4000, "g1-a2".into())],
        )
        .await;
    first.put_one("b", base + 2500, "g1-b1").await;
    second
        .put(
            "a",
            &[(base + 2000, "g2-a1".into()), (base + 3000, "g2-a2".into())],
        )
        .await;

    let handle = CloudWatchLogsActorHandle::new(cwl, Duration::from_secs(60));
    let formatter =
        LogFormatter::new("${timestamp} ${log_group_name} ${log_stream_name} ${message}").unwrap();
    let filter = format!(
        "^(?:{}|{})$",
        regex::escape(&first.name),
        regex::escape(&second.name)
    );
    let data = handle
        .get_logs_to_display(
            None,
            Some(filter),
            ts(base),
            ts(base + MINUTE_MS),
            formatter,
            CachePolicy::UseCache,
        )
        .await
        .unwrap();

    let expected: Vec<String> = [
        (1000, &first.name, "a", "g1-a1"),
        (2000, &second.name, "a", "g2-a1"),
        (2500, &first.name, "b", "g1-b1"),
        (3000, &second.name, "a", "g2-a2"),
        (4000, &first.name, "a", "g1-a2"),
    ]
    .iter()
    .map(|(offset, group, stream, message)| {
        format!("{} {} {} {}", iso(base + offset), group, stream, message)
    })
    .collect();
    assert_eq!(lines(&data), expected);
}

/// The format `${timestamp}` is documented to have, written out here instead of reusing the library's formatter.
fn iso(ms: i64) -> String {
    let text = ts(ms).strftime("%Y-%m-%dT%H:%M:%S.%3fZ").to_string();
    assert_eq!(text.len(), 24, "{text}");
    text
}

#[tokio::test]
#[ignore = "needs Ministack: scripts/ministack-test.sh"]
async fn timestamp_variable_has_fixed_millisecond_format() {
    let cwl = new_cwl().await;
    let group = TestGroup::create("format").await;
    // 2024-01-02T03:04:05.006Z, an exact value, and a whole second (which must still print `.000`).
    let fixed = 1_704_164_645_006i64;
    group
        .put(
            "s",
            &[(fixed, "fixed".into()), (fixed + 994, "whole-second".into())],
        )
        .await;
    let handle = CloudWatchLogsActorHandle::new(cwl, Duration::from_secs(60));
    let data = handle
        .get_logs_to_display(
            Some(group.name.clone()),
            None,
            ts(fixed - 1000),
            ts(fixed + 2000),
            LogFormatter::new("${timestamp}|${message}").unwrap(),
            CachePolicy::Bypass,
        )
        .await
        .unwrap();
    assert_eq!(
        lines(&data),
        [
            "2024-01-02T03:04:05.006Z|fixed",
            "2024-01-02T03:04:06.000Z|whole-second"
        ]
    );
}

#[tokio::test]
#[ignore = "needs Ministack: scripts/ministack-test.sh"]
async fn exact_log_group_name_does_not_match_a_regex_lookalike() {
    let cwl = new_cwl().await;
    let dotted_group = TestGroup::create("a.b").await;
    // The dot of the exact name must not match any character: replace it with an `x`.
    let lookalike_group = TestGroup::create_named(dotted_group.name.replace("a.b", "axb")).await;
    let base = now_ms() - 60 * MINUTE_MS;
    dotted_group.put_one("s", base + 1000, "from-dotted").await;
    lookalike_group.put_one("s", base + 1500, "from-lookalike").await;

    let handle = CloudWatchLogsActorHandle::new(cwl, Duration::from_secs(60));
    let got = display(
        &handle,
        &dotted_group.name,
        base,
        base + MINUTE_MS,
        CachePolicy::Bypass,
    )
    .await;
    assert_eq!(got, ["from-dotted"]);
}

// ---------------------------------------------------------------------------------------------------------------
// The cache, through the real actor.
// ---------------------------------------------------------------------------------------------------------------

#[tokio::test]
#[ignore = "needs Ministack: scripts/ministack-test.sh"]
async fn old_ranges_are_cached_until_the_ttl_expires() {
    // The "stale before the ttl" assertions only mean something if they ran well inside the ttl. On a slow
    // runner they may not have, so the scenario is retried with a longer ttl (the part after the ttl is
    // always checked). If even 16 s is not enough, the stale assertions are skipped with a printed note.
    const MARGIN: Duration = Duration::from_millis(1500);
    let mut conclusive = false;
    for ttl in [4u64, 8, 16].map(Duration::from_secs) {
        let cwl = new_cwl().await;
        let group = TestGroup::create("cache-ttl").await;
        let handle = CloudWatchLogsActorHandle::new(cwl, ttl);
        let now = now_ms();
        // The range ended 30 minutes ago, 25 minutes past the 5 after which results are cached, so no stall of a
        // runner can make it recent (the cache decision uses the clock at the time of each read).
        let (start, end) = (now - 60 * MINUTE_MS, now - 30 * MINUTE_MS);
        group.put_one("s", now - 45 * MINUTE_MS, "old-1").await;

        // The entry is inserted somewhere between `started` and `cached`, so it expires between
        // `started + ttl` and `cached + ttl`.
        let started = std::time::Instant::now();
        assert_eq!(
            display(&handle, &group.name, start, end, CachePolicy::UseCache).await,
            ["old-1"]
        );
        let cached = std::time::Instant::now();

        // An event that arrives later in the same, already cached, old minute range.
        group.put_one("s", now - 44 * MINUTE_MS, "old-2").await;

        let stale = display(&handle, &group.name, start, end, CachePolicy::UseCache).await;
        let inside_ttl = started.elapsed() + MARGIN < ttl;
        if inside_ttl {
            assert_eq!(stale, ["old-1"], "served from the cache before the ttl: stale");
        }

        assert_eq!(
            display(&handle, &group.name, start, end, CachePolicy::Bypass).await,
            ["old-1", "old-2"],
            "Bypass always reads fresh data"
        );
        // Bypass must not have refreshed the cache entry either.
        if inside_ttl && started.elapsed() + MARGIN < ttl {
            assert_eq!(
                display(&handle, &group.name, start, end, CachePolicy::UseCache).await,
                ["old-1"],
                "Bypass does not write the cache"
            );
        }

        // Always checked: after the ttl the entry is gone and the read is fresh.
        tokio::time::sleep(
            (cached + ttl + Duration::from_millis(300)).saturating_duration_since(std::time::Instant::now()),
        )
        .await;
        assert_eq!(
            display(&handle, &group.name, start, end, CachePolicy::UseCache).await,
            ["old-1", "old-2"],
            "fresh again after the ttl"
        );

        if inside_ttl {
            conclusive = true;
            break;
        }
        println!(
            "note: the stale-cache assertions were inconclusive with a ttl of {ttl:?} (slow machine); retrying"
        );
    }
    if !conclusive {
        println!("note: skipped the stale-cache assertions, the machine was too slow even for a 16 s ttl");
    }
}

#[tokio::test]
#[ignore = "needs Ministack: scripts/ministack-test.sh"]
async fn recent_ranges_are_never_cached() {
    let cwl = new_cwl().await;
    let group = TestGroup::create("cache-recent").await;
    let handle = CloudWatchLogsActorHandle::new(cwl, Duration::from_secs(600));
    let now = now_ms();
    // The range ends in the future, so it ended less than 5 minutes ago.
    let (start, end) = (now - 10 * MINUTE_MS, now + MINUTE_MS);
    group.put_one("s", now - 2 * MINUTE_MS, "recent-1").await;
    assert_eq!(
        display(&handle, &group.name, start, end, CachePolicy::UseCache).await,
        ["recent-1"]
    );
    group.put_one("s", now - MINUTE_MS, "recent-2").await;
    assert_eq!(
        display(&handle, &group.name, start, end, CachePolicy::UseCache).await,
        ["recent-1", "recent-2"],
        "a range that ended less than 5 minutes ago is read fresh every time, despite the 10 minute ttl"
    );

    // A range that ended 4 minutes ago is also still too recent to cache. That is only 1 minute short of the
    // 5 minute limit, so if the machine stalled for long since `now` was taken, the range may have become
    // cacheable (and stale) in the meantime: then the check is inconclusive and skipped with a note.
    let end = now - 4 * MINUTE_MS;
    group.put_one("s", now - 5 * MINUTE_MS, "edge-1").await;
    let before = display(&handle, &group.name, start, end, CachePolicy::UseCache).await;
    assert_eq!(before, ["edge-1"]);
    group.put_one("s", now - 4 * MINUTE_MS - 1000, "edge-2").await;
    let after = display(&handle, &group.name, start, end, CachePolicy::UseCache).await;
    if now_ms() - now < 30_000 {
        assert_eq!(after, ["edge-1", "edge-2"]);
    } else {
        println!("note: skipped the 4 minute edge assertion, the machine stalled for over 30 s");
    }
}

#[tokio::test]
#[ignore = "needs Ministack: scripts/ministack-test.sh"]
async fn a_zero_ttl_disables_the_cache() {
    let cwl = new_cwl().await;
    let group = TestGroup::create("cache-off").await;
    let handle = CloudWatchLogsActorHandle::new(cwl, Duration::ZERO);
    let now = now_ms();
    let (start, end) = (now - 60 * MINUTE_MS, now - 30 * MINUTE_MS);
    group.put_one("s", now - 45 * MINUTE_MS, "old-1").await;
    assert_eq!(
        display(&handle, &group.name, start, end, CachePolicy::UseCache).await,
        ["old-1"]
    );
    group.put_one("s", now - 44 * MINUTE_MS, "old-2").await;
    assert_eq!(
        display(&handle, &group.name, start, end, CachePolicy::UseCache).await,
        ["old-1", "old-2"]
    );
}

// ---------------------------------------------------------------------------------------------------------------
// Errors and clean up
// ---------------------------------------------------------------------------------------------------------------

#[tokio::test]
#[ignore = "needs Ministack: scripts/ministack-test.sh"]
async fn reading_a_deleted_log_group_is_an_error_not_a_panic() {
    let cwl = new_cwl().await;
    let group = TestGroup::create("deleted").await;
    let name = group.name.clone();
    group.put_one("s", now_ms() - 60 * MINUTE_MS, "x").await;
    group.delete().await;

    let direct = cwl.get_log_events(name.clone(), None, None, None).await;
    assert!(
        matches!(direct, Err(CloudWatchLogsError::FilterLogEventsError(_))),
        "{direct:?}"
    );

    let handle = CloudWatchLogsActorHandle::new(cwl, Duration::from_secs(60));
    let via_actor = handle.get_log_events(name.clone(), None, None, None).await;
    assert!(
        matches!(via_actor, Err(CloudWatchLogsError::FilterLogEventsError(_))),
        "{via_actor:?}"
    );
    let first = handle.get_first_event_time_for_log_group(name.clone()).await;
    assert!(first.is_err(), "{first:?}");

    // Asking for the display of a group that does not exist (any more) selects no group: empty, not an error.
    let now = now_ms();
    assert!(
        display(&handle, &name, now - 60 * MINUTE_MS, now, CachePolicy::Bypass)
            .await
            .is_empty()
    );
}

#[tokio::test]
#[ignore = "needs Ministack: scripts/ministack-test.sh"]
async fn get_logs_to_display_needs_a_name_or_a_filter() {
    let handle = CloudWatchLogsActorHandle::new(new_cwl().await, Duration::from_secs(60));
    let now = now_ms();
    let result = handle
        .get_logs_to_display(
            None,
            None,
            ts(now - MINUTE_MS),
            ts(now),
            message_formatter(),
            CachePolicy::UseCache,
        )
        .await;
    assert!(
        matches!(
            result,
            Err(CloudWatchLogsError::InvalidGetLogsToDisplayMessage(_))
        ),
        "{result:?}"
    );
}

#[tokio::test]
#[ignore = "needs Ministack: scripts/ministack-test.sh"]
async fn test_group_guard_deletes_the_group_when_dropped() {
    let client = setup_client(&ministack_endpoint()).await;
    let group = TestGroup::create("guard").await;
    let name = group.name.clone();
    assert!(group_exists(&client, &name).await);
    drop(group);
    assert!(!group_exists(&client, &name).await, "{name} was not cleaned up");
}
