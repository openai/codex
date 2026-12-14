#!/usr/bin/env bash
# Staple and verify the ticket on an already notarized app.
set -euo pipefail

app="${1:?missing app path}"
# Match a standalone URL or a failing URL field in stapler's NSError output.
lookup_re='(^|[[:space:]{])(NSErrorFailingURL(String)?Key=)?https://api\.apple-cloudkit\.com/database/[0-9]+/'
lookup_re+='com\.apple\.gk\.ticket-delivery/production/public/records/lookup([}]|,?([[:space:]]|$))'
for action in staple validate; do
  for attempt in 1 2 3; do
    status=0
    output="$(xcrun stapler "$action" "$app" 2>&1)" || status=$?
    printf '%s\n' "$output"
    if (( status == 0 )); then
      break
    fi

    # Exit 68 alone doesn't prove a transient error. Retry only a lost
    # connection to CloudKit during ticket lookup, and only this action.
    if [[ $attempt == 3 || $status != 68 ||
          $output != *"NSURLErrorDomain Code=-1005 "* ||
          ! $output =~ $lookup_re ]]; then
      exit "$status"
    fi
    delay=$((attempt * 10 + RANDOM % 10))
    echo "CloudKit connection lost during stapler $action; retrying in ${delay}s." >&2
    sleep "$delay"
  done
done
