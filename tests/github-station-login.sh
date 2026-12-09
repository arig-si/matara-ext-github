#!/bin/sh
# Offline tests for station/github-station-login. Needs gh, git, jq. curl is replaced by a fake
# that serves queued answers. Usage: tests/github-station-login.sh [path-to-script]
set -eu

script=$(cd "$(dirname "${1:-station/github-station-login}")" && pwd)/$(basename "${1:-station/github-station-login}")
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }
EMAIL="12345678+example-app[bot]@users.noreply.github.com"

# Fake curl: answer n is $root/answers/n (line 1 status, line 2 content type, rest body).
mkdir -p "$root/bin" "$root/answers" "$root/home"
cat >"$root/bin/curl" <<'FAKE'
#!/bin/sh
dir=$(dirname "$0")/..
n=$(($(cat "$dir/count" 2>/dev/null || echo 0) + 1))
echo "$n" >"$dir/count"
echo "$@" >"$dir/argv.$n"
cat >"$dir/stdin.$n"
while [ $# -gt 0 ]; do [ "$1" = --output ] && out=$2; shift; done
a="$dir/answers/$n"
[ -f "$a" ] || { printf '' >"$out"; printf 'text/plain 500'; exit 0; }
tail -n +3 "$a" >"$out"
printf '%s %s' "$(sed -n 2p "$a")" "$(sed -n 1p "$a")"
FAKE
chmod +x "$root/bin/curl"

answer() { # n status content-type body
  printf '%s\n%s\n%s\n' "$2" "$3" "$4" >"$root/answers/$1"
}
credential() { # n token seconds-until-expiry
  answer "$1" 200 application/json "$(jq -nc --arg t "$2" --arg e "$(jq -rn --argjson s "$3" 'now + $s | floor | todate')" --arg m "$EMAIL" \
    '{token: $t, expires_at: $e, commit_email: $m}')"
}
run() { # extra arguments for the script
  : >"$root/env"
  env -i HOME="$root/home" PATH="$root/bin:$PATH" MATARA_ENV_FILE="$root/env" MATARA_URL=http://matara.test \
    MATARA_WORK_ITEM_ID="${ITEM:-wi_01m9d8yps2fzcsq7rjq5gvq6hb}" MATARA_RUN=9 MATARA_TOKEN=fixture-bearer MATARA_FLOOR_NAME=' GitHub Example! ' \
    MATARA_REVISION=7 MATARA_STATION_NAME=build GIT_CONFIG_NOSYSTEM=1 sh "$script" "$@" >"$root/out" 2>"$root/err" </dev/null
}
value() { sed -n "s/^$1=//p" "$root/env"; }
ghtoken() { GH_CONFIG_DIR=$dir HOME=$root/home gh auth token; }

# 1. Login, identity, modes, one worker only, rerun with a custom name.
credential 1 first-test-token 3600
run || fail "setup: $(cat "$root/err")"
dir=$(value GH_CONFIG_DIR)
# shellcheck disable=SC2012
[ "$(ls -ld "$dir" | cut -c1-10)" = drwx------ ] || fail "directory mode"
# shellcheck disable=SC2012
[ "$(ls -l "$dir/hosts.yml" | cut -c1-10)" = -rw------- ] || fail "hosts.yml mode"
grep -q '^GH_TOKEN=$' "$root/env" || fail "GH_TOKEN not empty"
grep -q '^GITHUB_TOKEN=$' "$root/env" || fail "GITHUB_TOKEN not empty"
[ "$(value GIT_AUTHOR_NAME)" = github-example-r7-build ] || fail "default name"
[ "$(value GIT_COMMITTER_EMAIL)" = "$EMAIL" ] || fail "email"
[ "$(ghtoken)" = first-test-token ] || fail "gh token"
[ "$(HOME=$root/home git config --global user.name)" = github-example-r7-build ] || fail "git user.name"
if grep -q fixture-bearer "$root/argv.1"; then fail "bearer in curl arguments"; fi
grep -q 'Bearer fixture-bearer' "$root/stdin.1" || fail "bearer not sent"
if grep -q first-test-token "$root/out" "$root/err"; then fail "token printed"; fi
[ ! -e "$dir/response" ] || fail "the answer was left on disk"
pid=$(cat "$dir/renew.pid")
kill -0 "$pid" || fail "no renewal worker"
run --commit-name "Custom Name" || fail "second setup: $(cat "$root/err")"
[ "$(cat "$root/count")" = 1 ] || fail "second setup asked Matara again"
[ "$(cat "$dir/renew.pid")" = "$pid" ] || fail "second worker started"
[ "$(value GIT_AUTHOR_NAME)" = "Custom Name" ] || fail "custom name"
kill "$pid"

# 2. Refusals of the Extension are shown as written; anything else stays private.
while IFS='|' read -r status type reason; do
  rm -rf "$root/home/.matara-github" "$root/count"
  answer 1 "$status" "$type" "$reason"
  if run; then fail "setup passed on HTTP $status"; fi
  case $status/$type in
    400/text/vnd*|409/text/vnd*) [ "$(cat "$root/err")" = "github-station-login: $reason" ] || fail "refusal not shown: $(cat "$root/err")" ;;
    *) grep -q "HTTP $status" "$root/err" || fail "generic line missing"
       if grep -q "$reason" "$root/err" "$root/out"; then fail "body leaked"; fi ;;
  esac
  [ ! -s "$root/env" ] || fail "exports written after failure"
  if [ -e "$root/home/.matara-github/wi_01m9d8yps2fzcsq7rjq5gvq6hb/9/hosts.yml" ]; then fail "login written after failure"; fi
done <<EOF2
409|text/vnd.matara.github-station-refusal; charset=utf-8|Install the GitHub App and give it access to Outside/Project.
400|text/vnd.matara.github-station-refusal; charset=utf-8|The Matara Station data header is missing or invalid.
409|text/plain; charset=utf-8|fixture-token fixture-key
502|text/vnd.matara.github-station-refusal; charset=utf-8|fixture-token fixture-key
EOF2

# 3. Renewal: a failed attempt keeps the login, the next replaces it, a 401 stops the worker.
rm -rf "${root:?}/home" "$root/count"; mkdir "$root/home"; rm -f "$root"/answers/*
credential 1 first-test-token 902
answer 2 503 text/plain "sensitive error body"
credential 3 next-test-token 903
answer 4 401 application/json '{}'
run || fail "renewal setup: $(cat "$root/err")"
dir=$(value GH_CONFIG_DIR); pid=$(cat "$dir/renew.pid")
i=0
while [ "$(ghtoken)" != next-test-token ]; do
  i=$((i + 1)); [ "$i" -lt 60 ] || fail "token was not renewed"; sleep 1
done
[ "$(cat "$root/count")" -ge 3 ] || fail "no retry after the failure"
i=0
while kill -0 "$pid" 2>/dev/null; do
  i=$((i + 1)); [ "$i" -lt 60 ] || fail "worker kept running after 401"; sleep 1
done
# 3. Only Matara's Work Item ids are used in requests and paths.
for bad in test-item wi_01m9d8yps2fzcsq7rjq5gvq6h wi_01m9d8yps2fzcsq7rjq5gvq6hbb wi_81m9d8yps2fzcsq7rjq5gvq6hb \
  wi_01m9d8yps2fzcsq7rjq5gvq6hu wi_01M9d8yps2fzcsq7rjq5gvq6hb wo_01m9d8yps2fzcsq7rjq5gvq6hb \
  'wi_01m9d8yps2fzcsq7rjq5gv/..' ../../../../etc 'wi_01m9d8yps2fzcsq7rjq5gvq6h?'; do
  ITEM=$bad run && fail "accepted Work Item id $bad"
  grep -q 'invalid Matara Work Item or run' "$root/err" || fail "no refusal for $bad"
done
echo "all tests passed"
