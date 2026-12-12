#!/usr/bin/env bash

set -euxo pipefail

BASEDIR=$(realpath "$(dirname "$0")")

dnf -y install "${BASEDIR}"/pkg/cwl-mount-0.2.0-1-x86_64.rpm
/usr/bin/cwl-mount --help
/usr/bin/cwl-mount --region us-west-2 mount --log-group-name babynames-preprod-log-group-syslog /tmp/foo
