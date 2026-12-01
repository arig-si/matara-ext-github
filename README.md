# GitHub Extension for Matara

> Looking to install and use Matara? Start at the [quickstart](https://arig-si.github.io/getting-started/quickstart/). This repository is a Matara Extension; the `matara` command can download and run it for you.

> Found a bug or have an idea for this component? Open an issue in [arig-si/matara-ce](https://github.com/arig-si/matara-ce/issues). This repository does not take issues; report security problems privately through its Security tab.

The GitHub Extension gives a Station short-lived GitHub App installation credentials for the repositories and permissions declared on its Floor Revision. The Owner connects one GitHub App per Extension instance. A Station declaration can use repositories from one active installation of that App on GitHub.com.

## Start and connect a local stack

1. Install Docker with Compose 2.24 or newer and start Docker. Install a Matara CLI release that supports `matara docker extension`, or build that CLI from its source with `cargo install --locked --path .`. Use matching Matara and matarunner builds with Extension forwarding, Station setup, and `MATARA_REVISION` support. [Matara CLI installation](https://github.com/arig-si/matara-cli#install)
2. Start the local stack and sign in to the model provider used by the example Floor. When prompted, complete the Codex sign-in in your browser.

   ```sh
   matara docker up --extension github
   matara docker login codex
   matara docker status
   ```

   For an existing local stack, use `matara docker extension enable github`. Open the exact Owner link printed by the enable command, with the port and the `/#key=<owner key>` fragment included. The browser removes the fragment and exchanges the capability for a session. Keep the link private. Use the printed host as-is because the service checks the configured Host and Origin. `matara docker extension disable github` removes the registration and service and keeps the App data volume for re-enable.

   If you have built the Extension image locally and tagged it `matara-ext-github:local`, start the stack with `matara docker up --extension github --extension-image github=matara-ext-github:local`.
3. In the Extension's Owner page, choose the personal account flow or enter the GitHub organization login. Continue to GitHub, confirm creation of the private App in the intended account, and finish the callback in the same browser session. Follow the installation link, select the account, choose **Only select repositories**, and select the repositories your Stations will use. For an organization, involve an administrator authorized by its App policies. Return to the Owner page and verify that the intended installation and repositories appear.

If GitHub refuses the HTTP loopback manifest URL or callback, use a self-managed HTTPS Owner origin for the manifest flow, or configure an existing GitHub App as described below.

## Self-hosting and using an existing GitHub App

Run `ghcr.io/arig-si/matara-ext-github:latest` on a private network reachable from your Matara server, with container port `8080` and a persistent writable volume at `/data`. Provide a browser route bound to loopback for local use, or use an HTTPS reverse proxy for a remote Owner. At the reverse proxy, preserve the configured public Host and forward the browser's Origin unchanged. Keep the same public origin for the bootstrap page and the manifest callback at `/owner/callback`.

Register the **service address as reachable from Matara** while authenticated as the Matara Owner. Keep the returned key file private. Substitute your Matara Owner URL, token file, and private service address before running this example.

```sh
(
  umask 077
  set -C
  matara --url https://matara.example.com --token-file "$HOME/.config/matara/owner-token" \
    extension register si.arig.matara.github http://extension-github:8080 -o json \
    > github-registration.json
)
```

Set the following service environment variables in your deployment's private configuration.

| Variable | Value |
| --- | --- |
| `MATARA_EXTENSION_KEY` | The registration response's `data.key`. Registering again rotates it. Update and restart the service after rotation. |
| `MATARA_EXTENSION_OWNER_KEY` | A separate stable random capability. For example, generate 32 random bytes and encode them as unpadded base64url. |
| `MATARA_EXTENSION_PUBLIC_URL` | The exact browser origin, including a nondefault port if used. Omit the path and fragment. |
| `MATARA_GITHUB_APP_ID` | The numeric **App ID**, supplied together with the next setting when connecting an existing App. |
| `MATARA_GITHUB_APP_PRIVATE_KEY_FILE` | The container path to the existing App's PEM, mounted read-only and readable by the service user. |

Keep secret files at mode `0600` and the data directory at mode `0700`, owned by the service user so the service can write to the volume. Open `<MATARA_EXTENSION_PUBLIC_URL>/#key=<owner key>` directly in your browser. The browser capability is independent of the Matara registration key. A loopback host publication still leaves the container port reachable from peers on the bridge, so the Owner session is required there as well.

For a manifest App, leave both App-specific settings unset and follow the browser flow above. For an existing App, open that App's settings in GitHub and set the repository permissions the Stations need. Generate a private key, record the App ID from the App's settings, and start the service with the pair above. Use a fresh data volume for a different App. If the volume already holds an App, the configured identity must agree with it. Install the App from its GitHub settings, select the intended repositories, and verify the installation in the Extension's Owner page. This path uses the PEM directly and needs no manifest callback. Webhook subscriptions are unnecessary for either path.

## Choose a Station grant

Grant the Installation access to the repositories the Floor may use. Each Station then requests a subset using 1–500 distinct exact `owner/repo` names, with GitHub's case-insensitive matching, and a nonempty map of supported repository permissions. Each repository must resolve to the same active installation and match its account. Account and organization permissions are outside this grant. Matara forwards the pinned Station declaration and the Extension asks GitHub for both the repository and permission subsets. A Station cannot expand its grant by changing the token request. For work across installations, use separate Station declarations.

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

## Load a Floor with Station setup

This setup uses a Docker container per Work Item. Extend the matching runner image. The Station image needs `gh` (stock GitHub CLI, from your package manager or GitHub's releases), `git`, `curl` and `jq`, plus trusted CA certificates; any Linux image that has them works, whatever its distribution or CPU type. The setup command `github-station-login` is a short POSIX shell script that you can read from top to bottom; the Extension image carries it at `/usr/local/bin/github-station-login` and the Station image copies it from there. Set `RUNNER_IMAGE` to the tag or digest of a runner image with `MATARA_REVISION` support first.

```sh
docker build --build-arg RUNNER_IMAGE="${RUNNER_IMAGE:?Set RUNNER_IMAGE to the matching matarunner image}" \
  --tag matarunner-github:local - <<'DOCKERFILE'
ARG RUNNER_IMAGE
FROM ${RUNNER_IMAGE}
USER root
RUN apt-get update \
 && apt-get install -y --no-install-recommends gh git curl jq ca-certificates \
 && rm -rf /var/lib/apt/lists/*
COPY --from=ghcr.io/arig-si/matara-ext-github:latest /usr/local/bin/github-station-login /usr/local/bin/github-station-login
USER 1000:1000
DOCKERFILE
mkdir -p floors/github
```

If testing a locally built Extension image, use its tag as the `COPY --from` source as well as for the service image override.

Save the entire block as `floors/github/floor.yaml`. Replace `YOUR-OWNER/YOUR-REPO` with the exact repository selected during installation.

<!-- begin-floor-example -->
```yaml
floor: GitHub Example
runtime:
  docker:
    image: matarunner-github:local
top_group:
  name: github
  root_station: build
  stations:
    - name: build
      profiles:
        - name: default
          harness: codex
          model: gpt-6.2-sol
          when: Work in the selected GitHub repository
          recommended: true
      extensions:
        si.arig.matara.github:
          repositories:
            - YOUR-OWNER/YOUR-REPO
          permissions:
            contents: write
            pull_requests: read
      setup: github-station-login
```
<!-- end-floor-example -->

Load it and check registration. Select the local Matara target first with `matara use` if you have switched away from it.

```sh
matara floor load floors/github --make-default
matara floor extension status 'GitHub Example' -o text
```

The status should show `si.arig.matara.github` as `registered`. Registration status covers the Matara registry. The setup token request checks the connection and grant when the Station starts. The runner executes the setup in the work directory via `/bin/sh -s` with the harness home and inherited PATH. Only successful setup exports reach local Codex or Claude Code. Warm resume uses the existing environment and a replacement runner executes setup again. Remote ACP does not support these Floor fields.

Create a Work Order brief named `github-smoke.md` with a request to run these commands **in the Station shell**, substituting the same repository as in the Floor. Use HTTPS for the clone URL and remote.

```sh
repo=YOUR-OWNER/YOUR-REPO
command -v gh
git clone "https://github.com/$repo.git" github-smoke
cd github-smoke
branch="matara-smoke-$MATARA_WORK_ITEM_ID"
git switch -c "$branch"
git commit --allow-empty -s -m "Check Matara GitHub attribution"
git log -1 --format=fuller
git push origin "HEAD:refs/heads/$branch"
gh pr list --repo "$repo" --limit 1
```

Submit the brief from the Owner's terminal. Review the returned command outcomes and the author, committer, and sign-off from the commit log. Check the pushed branch in GitHub.

```sh
matara wo create github-smoke.md --floor 'GitHub Example' --budget 5
```

In the Station, `command -v gh` should find the stock `gh`. Setup installs the first credential before launching the harness, selects HTTPS for GitHub.com and configures Git with stock `gh auth setup-git`. Keep runner `GIT_CONFIG_PARAMETERS` so Matara repository credentials still work. Repository or command-line credential overrides can take precedence. Use HTTPS remotes on GitHub.com.

## Credential renewal and attribution

The Station makes an empty `POST $MATARA_URL/work_items/$MATARA_WORK_ITEM_ID/extensions/si.arig.matara.github/token` authenticated by its Work Item bearer. On success the Extension returns the following shape with `Cache-Control: no-store`.

```json
{
  "token": "<opaque GitHub installation token>",
  "expires_at": "2026-01-01T01:00:00Z",
  "commit_email": "12345678+example-app[bot]@users.noreply.github.com"
}
```

The script atomically installs `hosts.yml` with mode `0600` in a private mode-`0700` directory under `$HOME/.matara-github` for the Work Item and run. Setup exports `GH_CONFIG_DIR` and `GH_HOST` to the harness and clears `GH_TOKEN` and `GITHUB_TOKEN` so stock `gh` and Git's configured credential helper read the login file. Keep the directory private and avoid logging credential output.

GitHub installation tokens last up to one hour. A single background worker per run requests a replacement about 15 minutes before `expires_at`. It checks that the replacement extends the expiry, atomically replaces the login, and retries temporary failures while retaining the last valid credential. The Extension can reuse a token for the same grant only while more than 30 minutes remain. The worker stops when the container stops or when Matara definitively rejects the Work Item bearer or reports that the item ended. Docker container removal is the cleanup boundary. Tokens already issued can remain usable until GitHub expires or revokes them.

A command started immediately after a long container pause may need to be rerun if renewal has yet to complete. A running `gh` invocation or Git transfer can keep its previous credential after rotation. If an operation fails after expiry, check whether any write already happened before rerunning it. A replacement container runs setup again.

The default Git display name is the Floor name lowercased in the C locale with runs of non-ASCII-alphanumeric characters replaced by one hyphen, followed by `-r<revision>-<station>`. To choose a different name, use `setup: 'github-station-login --commit-name "My Station"'` in the Floor. Setup takes the e-mail from the App bot and sets Git configuration and the author and committer environment variables. A new `git commit -s` uses that committer identity in its `Signed-off-by` trailer. The shared bot e-mail lets GitHub associate commits with the App's bot account. Git metadata is editable. The App's push authentication establishes the actor for the push.
