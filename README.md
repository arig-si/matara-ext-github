# GitHub Extension for Matara

> Looking to install and use Matara? Start at the [quickstart](https://arig-si.github.io/getting-started/quickstart/). This repository is a Matara Extension.

> Found a bug or have an idea for this component? Open an issue in [arig-si/matara-ce](https://github.com/arig-si/matara-ce/issues). This repository does not take issues; report security problems privately through its Security tab.

The GitHub Extension gives a Station's agent short-lived GitHub App installation tokens for the repositories and permissions its Station declares. The Owner connects one GitHub App per Extension instance. A Station declaration can use repositories from one active installation of that App on GitHub.com.

It is a Matara Extension that speaks Extension protocol version 1: Matara opens a WebSocket to it, and it asks for one Extension Hook, `workbench/prepare`.

## Run and register it

Run `ghcr.io/arig-si/matara-ext-github:latest` on a private network reachable from your Matara server, with container port `8080` and a persistent writable volume at `/data`. Provide a browser route bound to loopback for local use, or use an HTTPS reverse proxy for a remote Owner. At the reverse proxy, preserve the configured public Host and forward the browser's Origin unchanged. Keep the same public origin for the bootstrap page and the manifest callback at `/owner/callback`.

Register the Extension as the Matara Owner, with the address **as reachable from Matara**: `ws://` or `wss://`, with the path `/matara`. Use `wss` unless the connection never leaves a trusted network. Substitute your Matara address, token file and service address.

```sh
(
  umask 077
  set -C
  printf 'header = "Authorization: Bearer %s"\n' "$(cat "$HOME/.config/matara/owner-token")" |
    curl --config - --fail-with-body --request PUT \
      --header 'Content-Type: application/json' \
      --data '{"websocket_url":"ws://extension-github:8080/matara"}' \
      https://matara.example.com/rest/v1/extensions/si.arig.matara.github \
    > github-registration.json
)
```

The response's `data.key` is the Extension's key, returned once. Keep the file private. Matara connects with that key and the Extension refuses any other. Registering again replaces the key, so update and restart the service afterwards.

While a registered Extension is not connected, Matara starts no Work Item. Delete the registration if you stop the service for good.

Set the following service environment variables in your deployment's private configuration.

| Variable | Value |
| --- | --- |
| `MATARA_EXTENSION_KEY` | The registration response's `data.key`. |
| `MATARA_EXTENSION_OWNER_KEY` | A separate stable random capability. For example, generate 32 random bytes and encode them as unpadded base64url. |
| `MATARA_EXTENSION_PUBLIC_URL` | The exact browser origin, including a nondefault port if used. Omit the path and fragment. |
| `MATARA_GITHUB_APP_ID` | The numeric **App ID**, supplied together with the next setting when connecting an existing App. |
| `MATARA_GITHUB_APP_PRIVATE_KEY_FILE` | The container path to the existing App's PEM, mounted read-only and readable by the service user. |

Keep secret files at mode `0600` and the data directory at mode `0700`, owned by the service user so the service can write to the volume. The browser capability is independent of the Matara registration key. A loopback host publication still leaves the container port reachable from peers on the bridge, so the Owner session is required there as well.

## Connect a GitHub App

Open `<MATARA_EXTENSION_PUBLIC_URL>/#key=<owner key>` in your browser. The browser removes the fragment and exchanges the capability for a session. Keep the link private.

On the Owner page, choose the personal account flow or enter the GitHub organization login. Continue to GitHub, confirm creation of the private App in the intended account, and finish the callback in the same browser session. Follow the installation link, select the account, choose **Only select repositories**, and select the repositories your Stations will use. For an organization, involve an administrator authorized by its App policies. Return to the Owner page and verify that the intended installation and repositories appear.

If GitHub refuses an HTTP loopback manifest URL or callback, use a self-managed HTTPS Owner origin for the manifest flow, or use an existing App: leave the browser flow out, open the App's settings in GitHub, set the repository permissions the Stations need, generate a private key, and start the service with `MATARA_GITHUB_APP_ID` and `MATARA_GITHUB_APP_PRIVATE_KEY_FILE`. Use a fresh data volume for a different App. If the volume already holds an App, the configured identity must agree with it. Install the App from its GitHub settings and select the intended repositories. Webhook subscriptions are unnecessary for either path.

## Choose a Station grant

Grant the Installation access to the repositories the Floor may use. Each Station then requests a subset using 1–500 distinct exact `owner/repo` names, with GitHub's case-insensitive matching, and a nonempty map of supported repository permissions. Each repository must resolve to the same active installation and match its account. Account and organization permissions are outside this grant. Matara sends the Station's declaration to the Extension, which asks GitHub for a token narrowed to both the repositories and the permissions. The agent cannot widen its own token. For work across installations, use separate Station declarations.

The manifest asks for the write levels below so the Owner can configure Stations for those operations. In each Station, request only the read or write level the work needs. For an existing App, check both the App's configured permissions and the installation's approved permissions after changes.

| Repository permission | Why the App requests it |
| --- | --- |
| `contents` | Read and clone with read access. Push with write access. |
| `pull_requests` | Read pull requests, or create and update them with write access. |
| `issues` | Read issues, or create and update them with write access. |
| `checks` | Read checks, or publish and update check runs with write access. |
| `actions` | Read workflow runs, or dispatch and manage runs with write access. |
| `workflows` | Change workflow files with write access in addition to contents write. |
| `metadata` | GitHub includes read access automatically. |

Installation tokens are subject to GitHub repository rules and organization policy. Use a disposable repository with an initial commit and allow the App to push a new branch for the smoke check below.

## Declare it in a Station

Put the grant under the Station's `extensions`, keyed by the Extension's identifier:

```yaml
stations:
  - name: build
    extensions:
      si.arig.matara.github:
        repositories:
          - YOUR-OWNER/YOUR-REPO
        permissions:
          contents: write
          pull_requests: write
    setup: |
      git clone https://github.com/YOUR-OWNER/YOUR-REPO.git
```

A Station without the entry gets nothing from the Extension.

Before the agent starts, and before the Station's `setup` script, the Extension mints a token and sets up the Workbench:

- installs `gh` into `~/.local/bin` when it finds none, at a pinned version with a checked checksum, for x86-64 or ARM64;
- writes `gh`'s `hosts.yml` for github.com;
- runs `gh auth setup-git`, so Git uses the token for HTTPS remotes on github.com;
- sets the global Git `user.name` to the Floor's name (lowercased, other characters replaced by hyphens), `-r`, the Revision's number and the Station's name, such as `story-room-r2-story-writer`, and `user.email` to the App bot's address. A Station can change either in its `setup` script.

The Workbench image needs `git`, `curl` and CA certificates, and, to have `gh` installed for it, access to github.com. When `gh` is installed by the Extension it is in `~/.local/bin`: Git finds it, but the agent runs `gh` by name only if the image's `PATH` includes that directory. Put `gh` in the image, or add the directory to its `PATH`.

If any of this fails, Matara's Setup fails and shows the reason as a Blocker on the Work Item.

## Credential renewal and attribution

GitHub installation tokens last up to one hour. The Extension asks Matara for a timer 50 minutes after writing a token, writes a fresh one into `hosts.yml` when it fires, and asks for the next. It stops when the Workbench is gone. A renewal that fails is retried by Matara each minute for an hour, then dropped, after which the Workbench's token expires. A running `gh` command or Git transfer can keep its previous token after renewal. Tokens already issued remain usable until GitHub expires or revokes them.

`GH_TOKEN` or `GITHUB_TOKEN` in the agent's environment takes precedence over `hosts.yml`; leave them unset. A new `git commit -s` uses the configured identity in its `Signed-off-by` trailer. The shared bot e-mail lets GitHub associate commits with the App's bot account. Git metadata is editable. The App's push authentication establishes the actor for the push.
