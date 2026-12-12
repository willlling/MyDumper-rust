#!/usr/bin/env bash
set -euo pipefail

uname -smr
rustc -vV
cargo build --release --locked
bin=target/release
"$bin/myloader-rs" fixtures/shop --dry-run
"$bin/mydumper-rs" --help
status=0
message=$("$bin/mydumper-rs" unused --database shop --port 0 --rows-per-file 1 2>&1) || status=$?
[[ $status == 1 && $message == 'error: invalid port' ]]
echo "Invalid port rejected before connection"
