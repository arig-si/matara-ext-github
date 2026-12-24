# Changelog

All notable changes to matara-ext-github are listed here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow [Semantic Versioning](https://semver.org/). The GitHub Extension is released on its own schedule, with its own version numbers.

## [Unreleased]

### Changed

- **Breaking:** the Extension now speaks Matara's Extension protocol: Matara connects to it over a WebSocket at `/matara`. Register it again with a `websocket_url` (`PUT /extensions/si.arig.matara.github`) and use the new key. It needs a Matara with Extension protocol version 1. (#13)
- **Breaking:** the Extension sets up `gh` and Git in the Workbench itself, before the Station's `setup` script, and renews the token. Remove `github-station-login` from your Stations; a Station that passed `--commit-name` can run `git config --global user.name` in its `setup`. A Workbench image needs `git` and `curl`, and `gh` is installed into `~/.local/bin` when missing. (#13)
- **Breaking:** a Station can declare at most 50 repositories, down from 500. (#13)
- Say user instead of person in CONTRIBUTING, following Matara's rename (#9)

### Removed

- **Breaking:** the `POST /token` endpoint that Matara forwarded to, and the `github-station-login` setup script. (#13)

## [0.1.0] - 2026-12-01

### Added

- The GitHub Extension (`si.arig.matara.github`). It gives Stations short-lived GitHub App installation tokens for the repositories and permissions their Floor Revision declares. An Owner page connects one private GitHub App, and the `github-station-login` setup helper, a shell script, installs and renews a Station's GitHub credentials. A Station image needs `gh`, `git`, `curl` and `jq` on PATH and can be any Linux image. (#4)
