
<h1 align="center">
  cwl-mount
</h1>

<h4 align="center">Mount AWS CloudWatch logs as a file system.</h4>

<p align="center">
  <a href="https://cirrus-ci.com/github/asimihsan/cwl-mount">
    <img src="https://api.cirrus-ci.com/github/asimihsan/cwl-mount.svg"
         alt="Build Status">
  </a>
</p>

<p align="center">
  <a href="#key-features">Key Features</a> •
  <a href="#how-to-use">How To Use</a> •
  <a href="#installation">Installation</a> •
  <a href="#credits">Credits</a> •
  <a href="#license">License</a>
</p>

`cwl-mount` mounts an AWS CloudWatch Logs log group as a file system. This lets you use everyday utilities
like `cat`, `grep`, and shell globbing and query your logs.

![screenshot](https://cwl-mount-readme.s3.us-west-2.amazonaws.com/demo2.gif)

## What problem does `cwl-mount` solve

AWS CloudWatch Logs Insights is powerful but only returns a maximum of 10,000 results with no option to
paginate results [1]. AWS CloudWatch Logs lets you filter logs but does not allow you to show logs before and
after matches. You can export CloudWatch logs to S3 but this can take up to 12 hours [3]. You can stream your
CloudWatch Logs to another data store but will pay for the streaming out and extra infrastructure [4].

Filling in the gap, `cwl-mount` has no upper limit on the number of logs you can search over, allows you to
run `grep -C` to search with context, can be used immediately, and does not require additional infrastructure.

[1]
https://docs.aws.amazon.com/AmazonCloudWatchLogs/latest/APIReference/API_StartQuery.html#API_StartQuery_RequestSyntax

[2] https://docs.aws.amazon.com/AmazonCloudWatch/latest/logs/cloudwatch_limits_cwl.html

[3] https://docs.aws.amazon.com/AmazonCloudWatch/latest/logs/S3Export.html

[4] https://docs.aws.amazon.com/AmazonCloudWatch/latest/logs/Subscriptions.html

## Key Features

* Access CloudWatch logs as if they are files. Use `cat` on certain time ranges, `grep --context`, etc.
* Query latest logs instantaneouly; don't wait for S3 exports or transferring to a stream.
* Cross platform
  - Natively supports Linux and Mac OS X.
  - Run on Windows via a Docker container.

## How To Use

You need IAM credentials for a IAM user or IAM role that can call
[`logs:FilterLogEvents`](https://docs.aws.amazon.com/AmazonCloudWatchLogs/latest/APIReference/API_FilterLogEvents.html)
and
[`logs:DescribeLogGroups`](https://docs.aws.amazon.com/AmazonCloudWatchLogs/latest/APIReference/API_DescribeLogGroups.html).

### Natively on Linux and Mac OS X

In one Terminal tab:

```
mkdir /tmp/foo
cwl-mount --region us-west-2 mount --log-group-name babynames-preprod-log-group-syslog /tmp/foo
```

In a second tab:

```
➜  ~ ls -l /tmp/foo

total 0
drwxrwxrwx  2 asimi  staff  0 Dec 31  1969 2021

➜  ~ ls -l /tmp/foo/2021/12/04/00-{00,01,02,03,04,05}
-rwxrwxrwx  1 asimi  staff  2147483647 Dec 31  1969 /tmp/foo/2021/12/04/00-00
-rwxrwxrwx  1 asimi  staff  2147483647 Dec 31  1969 /tmp/foo/2021/12/04/00-01
-rwxrwxrwx  1 asimi  staff  2147483647 Dec 31  1969 /tmp/foo/2021/12/04/00-02
-rwxrwxrwx  1 asimi  staff  2147483647 Dec 31  1969 /tmp/foo/2021/12/04/00-03
-rwxrwxrwx  1 asimi  staff  2147483647 Dec 31  1969 /tmp/foo/2021/12/04/00-04
-rwxrwxrwx  1 asimi  staff  2147483647 Dec 31  1969 /tmp/foo/2021/12/04/00-05

➜  ~ cat /tmp/foo/2021/12/04/00-{00,01,02,03,04,05}
[i-03e71e7954a899acb] Dec  4 00:00:07 ip-10-0-0-62 systemd[1]: Starting Rotate log files...
[i-03e71e7954a899acb] Dec  4 00:00:07 ip-10-0-0-62 systemd[1]: Starting Daily man-db regeneration...
[i-03e71e7954a899acb] Dec  4 00:00:07 ip-10-0-0-62 systemd[1]: logrotate.service: Succeeded.
[i-03e71e7954a899acb] Dec  4 00:00:07 ip-10-0-0-62 systemd[1]: Finished Rotate log files.
[i-03e71e7954a899acb] Dec  4 00:00:07 ip-10-0-0-62 systemd[1]: man-db.service: Succeeded.
[i-03e71e7954a899acb] Dec  4 00:00:07 ip-10-0-0-62 systemd[1]: Finished Daily man-db regeneration.[i-03e71e7954a899acb] Dec  4 00:03:01 ip-10-0-0-62 CRON[40987]: (root) CMD (/bin/sleep $[ ( $RANDOM % 3000 ) + 1 ]s; rm -f /var/log/awsagent-update.log; umask 037 && /opt/aws/awsagent/bin/update > /var/log/awsagent-update.log 2>&1)%
```

### Live tail

The mount root contains a special read-only file named `tail`. Reading it streams new log events as they
arrive, formatted with `--output-format`, for the log groups selected by `--log-group-name` or
`--log-group-filter`:

```
cat /tmp/foo/tail
tail -n +1 -f /tmp/foo/tail
grep --line-buffered ERROR /tmp/foo/tail
```

* The file reports a size of 0 and never reaches end of file. **GNU `tail -f <mount>/tail` is not
  supported**: it waits for end of file before printing (the last 10 lines), so it prints nothing, and
  `tail -n +1 -f` only prints promptly to a terminal (its output to a pipe is buffered). Prefer `cat`, e.g.
  `cat /tmp/foo/tail | head -n 2`.

* `tail` appears in the root listing, so recursive tools (`grep -r`, `find -exec cat`, `rsync`, indexers)
  will open it and block forever. Exclude it (`grep -r --exclude=tail ...`) or point the tool at a specific
  path instead of the mount root.

* Each `open` of `<mount>/tail` starts its own CloudWatch Logs
  [`StartLiveTail`](https://docs.aws.amazon.com/AmazonCloudWatchLogs/latest/APIReference/API_StartLiveTail.html)
  session; closing the file ends it. You need `logs:StartLiveTail` in addition to the permissions above.
* `--max-tail-sessions <N>` (default 8, minimum 1) caps the number of concurrently open `tail` handles per
  mount; opening one more fails with `EBUSY` ("Device or resource busy"). A handle that is opened but never
  read from for 60 seconds is closed by the mount (later reads on it fail with `EBADF`).
* `--tail-filter-pattern <pattern>` applies a CloudWatch Logs
  [filter pattern](https://docs.aws.amazon.com/AmazonCloudWatch/latest/logs/FilterAndPatternSyntax.html) to
  the stream, e.g. `--tail-filter-pattern ERROR`.
* Live tail supports at most **10 log groups** per session. If `--log-group-filter` matches more than 10,
  opening `tail` fails with `E2BIG` ("Argument list too long"); if nothing matches it fails with `ENOENT`.
  Details are logged at error level, so they show by default.
* `--log-group-name` is matched exactly, using a server side name prefix lookup. `--log-group-filter` is an
  **unanchored regular expression** matched against every log group name in the account (`prod` matches
  `my-prod-app`; use `^prod-` to anchor).
* Sessions longer than the service limit (3 hours) are reconnected automatically after a short backoff.
  Events ingested while reconnecting are not replayed, so there can be a small gap. After 5 consecutive
  failed or very short sessions reads fail with `EIO`; a session that delivers an event or lasts 30s+
  resets the count, so quiet log groups are fine. Errors that cannot succeed on retry (access denied, log
  group not found, invalid parameters) fail with `EIO` immediately, unless the tail already worked for this
  mount (e.g. credential rotation), in which case the 5 failure budget applies. If the event rate exceeds
  the service limit the stream is sampled and a warning is logged.
* The AWS SDK sends live tail requests to the `stream-` prefixed CloudWatch Logs endpoint host (for example
  `stream-logs.us-west-2.amazonaws.com`). Make sure that host is reachable from your network or VPC
  endpoint configuration.

### Bypassing the cache: `nocache`

`<mount>/nocache/` mirrors the normal time tree (`<mount>/nocache/<yyyy>/<mm>/<dd>/<HH-MM>`). Reading a minute
file there always fetches fresh data from CloudWatch Logs. The root listing is the years, then `nocache`, then
`tail`. `tail` exists only at the root, not under `nocache`.

```sh
cat /tmp/foo/2023/12/04/00-07          # may be served from the cache
cat /tmp/foo/nocache/2023/12/04/00-07  # always asks CloudWatch Logs
```

* **The cache** is an in-process LRU of the formatted output for a minute range, holding up to 60 minute
  ranges, each for at most the cache TTL (15 minutes by default, see `--cache-ttl` below). A range is only
  cached if it ended more than 5 minutes ago, so recent minutes are always fetched fresh. The cache is not
  shared between mounts and is lost when `cwl-mount` exits.
* **`--cache-ttl <DURATION>` (default `15m`):** an entry is used for `DURATION` after it was stored (a flat
  time to live from insertion; reading it does not extend it). Once it is `DURATION` old, the next read
  treats it as missing, fetches fresh data from CloudWatch Logs and stores that with a new age. Expiry is
  checked on read; there is no background sweep, so an expired entry that is not read again just stays in the
  LRU until it is evicted or replaced. `DURATION` is a whole number of seconds (`900`) or a whole number
  followed by one lowercase suffix: `s`, `m`, `h` or `d` (`30s`, `15m`, `2h`, `1d`). `0` disables the cache
  entirely: nothing is read from or written to it. Whitespace, signs, decimals, uppercase suffixes and other
  suffixes are rejected, as is anything above 3650 days. There is no "never expire" keyword; pass a large
  value such as `365d` for effectively unlimited. Reads through `nocache` ignore the TTL (they never use the
  cache).
* **Behaviour change from earlier versions:** the default 15 minute TTL is new. Before `--cache-ttl`, entries
  lived until LRU eviction. If you relied on old ranges staying cached indefinitely, pass a large value such as
  `--cache-ttl 365d` (the maximum is `3650d`). Late-arriving events show up once the entry has expired, or
  immediately through `nocache`.
* **When to use `nocache`:** CloudWatch Logs can ingest events late. If a minute older than 5 minutes was read
  before those events arrived, the normal path keeps returning the first result until its cache entry
  expires (at most `--cache-ttl` after it was stored) or is evicted. Read the same file under `nocache` to
  see the current data right away, or lower `--cache-ttl` / use `--cache-ttl 0`. `nocache` reads neither
  read from nor write to the cache.
* **Errors:** a minute file is built from every matching log group. If fetching any one log group fails
  (or its fetch task panics), the whole read fails with `EIO`: there is no partial output (fail-closed). The
  other groups' in-flight fetches are cancelled, and nothing is cached for the failed read, so a retry
  fetches every group again. The log group named in the error log is the first one to fail (arbitrary
  among failures that happen at the same time).
* **Cost and snapshots:** every **open** of a file under `nocache` is one CloudWatch Logs API call (subject
  to the API TPS limit and pricing), no matter how many `read` calls it takes to deliver the output. The
  fetch happens at the first read of the handle. Each open handle shows a consistent snapshot taken at that
  first read; holding a handle open does not refresh it, so close and re-open the file (or run `cat` again)
  to see newer data. Different opens never share data. The same per-open snapshot applies to the normal
  tree, where the fetch can be served from the cache, so a snapshot taken from the cache can be as old as
  the TTL (plus the time it stays open). Every open handle keeps its fetched snapshot (the
  full formatted output of that minute range) in memory until it is closed; there is no cap on the number
  of handles or on total bytes. On the cached path the snapshot may share a buffer with an LRU cache entry,
  so it can keep an evicted entry alive until the handle is closed. Avoid holding many handles to large
  minutes open. Don't point recursive tools (`grep -r`, `find`) at
  `nocache` unless you want that many API calls.
* **Memory/startup:** the directory tree (years, months, days and minute files, including `nocache`) is
  virtual: no node is stored per file or directory, they are derived from the path or inode when looked up or
  listed. Building it is constant time, and its memory use does not depend on the time range. The tree covers
  whole calendar years of the mount-start window `[now - 365 days, now]`: every year that window touches,
  January 1 to December 31, so usually two calendar years (about 730 days, including future days up to
  December 31 of the current year; `now` is read once, at mount start). The previous eager tree held
  about 1.05 million nodes for that. Measured on one machine (so treat as indicative): idle resident memory
  was 13.3 MB for a release build (23.8 MB debug) versus roughly 299-319 MB (debug) with the old eager tree,
  about 278 MB of which was the tree alone; the time from process start to the first `ls` was about 0.03 s
  (release); and resident memory stayed flat (13.6 MB) after traversing all 1,052,715 entries. What uses
  memory now is the runtime and AWS SDK, the logs cache, and open handles (see above).
  The year window is fixed at mount start: a mount that keeps running across New Year has no directory for
  the new year until it is unmounted and mounted again (this is how it has always behaved).
  Inodes encode the date: they are 64-bit values that do not follow the numbering of earlier versions, and
  under `nocache` bit 62 is also set. That is fine on 64-bit systems; 32-bit userland built without large
  file support (`_FILE_OFFSET_BITS=64`) may get `EOVERFLOW` from `stat` (and `ls -i`) on the year, month,
  day and minute entries.

### Docker, for any OS

Since `cwl-mount` requires FUSE it will not work out of the box on Windows. You can instead use a [Docker
container](https://gallery.ecr.aws/b5u6b4p0/cwl-mount):

```
docker run \
    --privileged \
    --interactive \
    --tty \
    --env-file $HOME/.aws_kitten_cat_credentials_docker \
    public.ecr.aws/b5u6b4p0/cwl-mount:latest
```

The contents of `env-file` are some IAM role credentials that have access to
[`logs:FilterLogEvents`](https://docs.aws.amazon.com/AmazonCloudWatchLogs/latest/APIReference/API_FilterLogEvents.html)
and
[`logs:DescribeLogGroups`](https://docs.aws.amazon.com/AmazonCloudWatchLogs/latest/APIReference/API_DescribeLogGroups.html),
and look like:

```
AWS_ACCESS_KEY_ID=ABCDE
AWS_SECRET_ACCESS_KEY=fghij
AWS_REGION=us-west-2
```

Live tail note: detecting a killed reader (so `Ctrl-C` on `cat <mount>/tail` returns promptly) reads
`/proc/<tid>/status` of the reading thread. This only works when the daemon's `/proc` is in the same pid
namespace as the readers. In a container with its own pid namespace, a killed reader may hang until the
next event arrives.

### Usage help

```
cwl-mount 0.1.2

USAGE:
    cwl-mount [FLAGS] [OPTIONS] --region <region> [SUBCOMMAND]

FLAGS:
    -h, --help       Prints help information
    -V, --version    Prints version information
    -v, --verbose    Verbose output. Set three times for maximum verbosity.

OPTIONS:
        --region <region>    AWS region, e.g. 'us-west-2'
        --tps <tps>          Transactions per second (TPS) at which to call AWS CloudWatch Logs. [default: 5]

SUBCOMMANDS:
    help               Prints this message or the help of the given subcommand(s)
    list-log-groups    List AWS CloudWatch Logs log groups then quit.
    mount              Mount AWS CloudWatch Logs to a directory.
```

You can list log groups using `cwl-mount list-log-groups`:

```
cwl-mount-list-log-groups
List AWS CloudWatch Logs log groups then quit.

USAGE:
    cwl-mount --region <region> list-log-groups

FLAGS:
    -h, --help       Prints help information
    -V, --version    Prints version information
```

You can mount logs using `cwl-mount mount`:

```
cwl-mount-mount
Mount AWS CloudWatch Logs to a directory.

USAGE:
    cwl-mount --region <region> mount [FLAGS] [OPTIONS] <mount-point> <--log-group-name <log-group-name>|--log-group-filter <log-group-filter>>

FLAGS:
        --allow-root    Allow root user to access filesystem
    -h, --help          Prints help information
    -V, --version       Prints version information

OPTIONS:
        --cache-ttl <cache-ttl>
            How long a cached minute range is used before it is fetched again: seconds or a number with a suffix s, m,
            h or d (e.g. 900, 30s, 15m, 2h, 1d). 0 disables the cache. Reading through `<mount>/nocache` always
            bypasses the cache. [default: 15m]
        --log-group-filter <log-group-filter>    CloudWatch Logs log group filter, a regular expression
        --log-group-name <log-group-name>        CloudWatch Logs log group name
        --max-tail-sessions <max-tail-sessions>
            Maximum number of concurrently open `<mount>/tail` handles; each is one StartLiveTail session. Further
            opens fail with EBUSY. [default: 8]
        --output-format <output-format>
            Output format string. Valid parameters to use are [log_group_name, event_id, ingestion_time,
            log_stream_name, message, timestamp]. [default: [${log_stream_name}] ${message}]
        --tail-filter-pattern <tail-filter-pattern>
            CloudWatch Logs filter pattern applied to the live tail file `<mount>/tail`

ARGS:
    <mount-point>    Mount the AWS CloudWatch logs at the given directory
```

### Troubleshooting

If you get an error about the directory already being mounted, try `umount /tmp/foo` first.

I recommend always passing in the AWS region in `--region`, even if you have the `AWS_REGION` environment
variable set, otherwise STS temporary credentials may not work.

## Installation

Linux with RPM:

```
wget https://github.com/asimihsan/cwl-mount/releases/download/v0.1.2/cwl-mount-0.1.2-1-x86_64.rpm
yum localinstall cwl-mount-0.1.2-1-x86_64.rpm
cwl-mount --help
```

Linux with DEB:

```
wget https://github.com/asimihsan/cwl-mount/releases/download/v0.1.2/cwl-mount-0.1.2-1-x86_64.deb
apt -y install gdebi
gdebi cwl-mount-0.1.2-1-x86_64.deb
cwl-mount --help
```

Mac:

```
# If this is the first time you've installed macfuse, you will need to restart after this.
brew install macfuse

mkdir $HOME/bin
wget https://github.com/asimihsan/cwl-mount/releases/download/v0.1.2/cwl-mount-0.1.2-darwin-x64_64.tar.gz
tar xvf cwl-mount-0.1.2-darwin-x64_64.tar.gz --directory $HOME/bin
$HOME/bin/cwl-mount --help
```

## Credits

- This README file is based off of
  [`electron-markdownify`](https://github.com/amitmerchant1990/electron-markdownify#readme).

## Maintainer instructions

`./release.sh` combines all the steps below in the correct order.

### Building runnable Docker container and publishing it

```
docker build --squash . --file Dockerfile.runnable --tag cwl-mount:latest

source ~/.aws_kitten_cat_credentials
aws ecr-public get-login-password --region us-east-1 | docker login --username AWS --password-stdin public.ecr.aws/kittencat
docker tag cwl-mount:latest public.ecr.aws/kittencat/cwl-mount:latest
docker push public.ecr.aws/kittencat/cwl-mount:latest
```

To run it:

```
docker run \
    --privileged \
    --interactive \
    --tty \
    --env-file $HOME/.aws_kitten_cat_credentials_docker \
    cwl-mount:latest
```

The contents of `env-file` are some credentials like:

```
AWS_ACCESS_KEY_ID=ABCDE
AWS_SECRET_ACCESS_KEY=fghij
AWS_REGION=us-west-2
```

### Building RPM

```
docker build . --file Dockerfile.amazonlinux2 --tag cwl-mount-al2:latest

docker run \
    --privileged \
    --interactive \
    --tty \
    --volume "$(pwd):/workspace" \
    --workdir /workspace \
    --env-file $HOME/.aws_kitten_cat_credentials_docker \
    cwl-mount-al2:latest ./build_rpm.sh

rmdir /tmp/foo ; mkdir /tmp/foo
docker run \
    --cap-add SYS_ADMIN \
    --device /dev/fuse \
    --privileged \
    --interactive \
    --tty \
    --volume "$(pwd):/workspace" \
    --volume "/tmp/foo:/tmp/foo" \
    --workdir /workspace \
    --env-file $HOME/.aws_kitten_cat_credentials_docker \
    public.ecr.aws/amazonlinux/amazonlinux:2 ./test_rpm.sh
```

### Building DEB

```
docker build . --file Dockerfile.debian --tag cwl-mount-debian:latest

docker run \
    --privileged \
    --interactive \
    --tty \
    --volume "$(pwd):/workspace" \
    --workdir /workspace \
    --env-file $HOME/.aws_kitten_cat_credentials_docker \
    cwl-mount-debian:latest ./build_deb.sh
```

### Building for Mac

```
./build_mac.sh
```

### Recording a demo

See: https://terminalizer.com/docs

```
npm install -g terminalizer

[ ! -d $HOME/demo ] && mkdir $HOME/demo
cd $HOME/demo
terminalizer record demo

# inside the demo...

tmux
# ...

cwl-mount --region us-west-2 list-log-groups
cwl-mount --region us-west-2 mount --log-group-filter '^babynames-preprod' --output-format '[$log_group_name] [$log_stream_name] [$timestamp] $message' /tmp/foo

# when you're done
CTRL-D

terminalizer render demo

# optimize it
brew install gifsicle

gifsicle --info render1639870257301.gif
gifsicle render1639870257301.gif \
    --colors 64 \
    --optimize=3 \
    --lossy=80 \
    --threads=4 \
    --disposal background \
    --no-conserve-memory \
    --output demo2.gif
```

### References

How to set up Rust actors

-   Rust actors, channels, tasks: https://ryhl.io/blog/actors-with-tokio/
-   Rust channels and tasks: https://tokio.rs/tokio/tutorial/channels

## License

Apache License 2.0
