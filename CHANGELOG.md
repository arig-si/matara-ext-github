# Changelog

All notable changes to matara-ext-github are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/). The GitHub Extension is released on its own schedule, with its own version numbers.

## [Unreleased]

## [0.1.0] - 2026-12-01

### Added

- The GitHub Extension (`si.arig.matara.github`). It gives Stations short-lived GitHub App installation tokens for the repositories and permissions their Floor Revision declares. An Owner page connects one private GitHub App, and the `github-station-login` setup helper, a shell script, installs and renews a Station's GitHub credentials. A Station image needs `gh`, `git`, `curl` and `jq` on PATH and can be any Linux image. (#4)
