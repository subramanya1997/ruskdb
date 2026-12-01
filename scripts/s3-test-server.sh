#!/usr/bin/env bash
# Start a throwaway RustFS (S3-compatible) server in Docker and create a bucket.
#
#   scripts/s3-test-server.sh start   # run the container, wait until ready, create the bucket
#   scripts/s3-test-server.sh env     # print the env vars the conformance test needs
#   scripts/s3-test-server.sh stop    # remove the container
#
# Locally:
#   scripts/s3-test-server.sh start
#   eval "$(scripts/s3-test-server.sh env)"
#   cargo test -p ruskdb-storage --test remote -- --nocapture
#   scripts/s3-test-server.sh stop
#
# The credentials are throwaway values for a local container, not real ones.
set -euo pipefail

IMAGE="${S3_TEST_IMAGE:-rustfs/rustfs:1.0.7}"
NAME="${S3_TEST_NAME:-ruskdb-s3-test}"
PORT="${S3_TEST_PORT:-9000}"
BUCKET="${S3_TEST_BUCKET:-ruskdb-test}"
ACCESS_KEY="ruskdb-test-key"
SECRET_KEY="ruskdb-test-secret"
ENDPOINT="http://127.0.0.1:${PORT}"

start() {
  docker rm -f "$NAME" >/dev/null 2>&1 || true
  docker run -d --name "$NAME" -p "127.0.0.1:${PORT}:9000" \
    -e RUSTFS_ACCESS_KEY="$ACCESS_KEY" -e RUSTFS_SECRET_KEY="$SECRET_KEY" \
    "$IMAGE" /data >/dev/null

  # Any HTTP answer (even 403 for the anonymous probe) means the server is up.
  for _ in $(seq 1 60); do
    if curl -s -o /dev/null "$ENDPOINT/"; then break; fi
    sleep 1
  done

  # Create the bucket with a SigV4-signed PUT; 200 means created, 409 means it already exists.
  status=$(curl -s -o /dev/null -w '%{http_code}' -X PUT \
    --aws-sigv4 "aws:amz:us-east-1:s3" --user "${ACCESS_KEY}:${SECRET_KEY}" \
    "$ENDPOINT/$BUCKET")
  case "$status" in
    200|409) echo "bucket $BUCKET ready at $ENDPOINT" >&2 ;;
    *) echo "creating bucket failed (HTTP $status)" >&2; docker logs "$NAME" >&2; exit 1 ;;
  esac
}

print_env() {
  cat <<ENV
export RUSKDB_TEST_STORAGE=s3://${BUCKET}/conformance
export AWS_ACCESS_KEY_ID=${ACCESS_KEY}
export AWS_SECRET_ACCESS_KEY=${SECRET_KEY}
export AWS_ENDPOINT=${ENDPOINT}
export AWS_REGION=us-east-1
export AWS_ALLOW_HTTP=true
ENV
}

case "${1:-}" in
  start) start ;;
  env) print_env ;;
  stop) docker rm -f -v "$NAME" >/dev/null 2>&1 || true ;;
  *) echo "usage: $0 start|env|stop" >&2; exit 2 ;;
esac
