# shellcheck shell=sh
set -eu
umask 077

token=$MATARA_GITHUB_TOKEN
unset MATARA_GITHUB_TOKEN

dir=${GH_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/gh}
mkdir -p "$dir"
printf 'github.com:\n    users:\n        "%s":\n            oauth_token: "%s"\n    user: "%s"\n    oauth_token: "%s"\n    git_protocol: https\n' \
  "$MATARA_GITHUB_LOGIN" "$token" "$MATARA_GITHUB_LOGIN" "$token" >"$dir/hosts.yml.new"
mv -f "$dir/hosts.yml.new" "$dir/hosts.yml"
