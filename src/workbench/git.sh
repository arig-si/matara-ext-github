# shellcheck shell=sh

unset GH_TOKEN GITHUB_TOKEN
gh=$(command -v gh || echo "$HOME/.local/bin/gh")
"$gh" auth setup-git --hostname github.com
git config --global user.name "$MATARA_GITHUB_COMMIT_NAME"
git config --global user.email "$MATARA_GITHUB_COMMIT_EMAIL"
