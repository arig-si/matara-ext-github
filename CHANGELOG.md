# Changelog

All notable changes to matara-ext-github are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/). The GitHub Extension is released on its own schedule, with its own version numbers.

## [Unreleased]

### Fixed

- Station setup works with Matara's current Work Item ids, such as `wi_01m9d8yps2fzcsq7rjq5gvq6hb`. `github-station-login` no longer fails with "invalid Matara Work Item or run", and the Extension accepts the prefixed Work Order and Work Item ids in a Station's context. (#PR)

## [0.1.0] - 2026-12-01

### Added

- The GitHub Extension (`si.arig.matara.github`). It gives Stations short-lived GitHub App installation tokens for the repositories and permissions their Floor Revision declares. An Owner page connects one private GitHub App, and the `github-station-login` setup helper, a shell script, installs and renews a Station's GitHub credentials. A Station image needs `gh`, `git`, `curl` and `jq` on PATH and can be any Linux image. (#4)
