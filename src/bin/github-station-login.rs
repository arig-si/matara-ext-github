use std::env;
use std::fs::{self, DirBuilder, File, OpenOptions, TryLockError};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use tempfile::NamedTempFile;
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

const HOST: &str = "github.com";
const REFUSAL_CONTENT_TYPE: &[u8] = b"text/vnd.matara.github-station-refusal; charset=utf-8";
const RENEW_BEFORE: time::Duration = time::Duration::minutes(15);
const RETRY_AFTER: time::Duration = time::Duration::seconds(10);

fn main() -> std::process::ExitCode {
    let args: Vec<_> = env::args().skip(1).collect();
    let result = match args.as_slice() {
        [mode, expiry] if mode == "--renew" => renew(expiry),
        [] => setup(None),
        [flag, name] if flag == "--commit-name" => setup(Some(name)),
        _ => Err(anyhow::anyhow!(
            "usage: github-station-login [--commit-name NAME]"
        )),
    };
    match result {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("github-station-login: {error}");
            std::process::ExitCode::FAILURE
        }
    }
}

struct Station {
    dir: PathBuf,
    endpoint: String,
    bearer: String,
}

impl Station {
    fn from_env() -> Result<Self> {
        let item = required("MATARA_WORK_ITEM_ID")?;
        let run = required("MATARA_RUN")?;
        ensure!(
            item.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                && run.bytes().all(|b| b.is_ascii_digit()),
            "invalid Matara Work Item or run"
        );
        let home = PathBuf::from(required("HOME")?);
        ensure!(home.is_absolute(), "HOME must be an absolute path");
        let url = required("MATARA_URL")?;
        let bearer = required("MATARA_TOKEN")?;
        ensure!(
            bearer.bytes().all(|b| b.is_ascii_graphic()),
            "invalid Matara bearer"
        );
        Ok(Self {
            dir: home.join(".matara-github").join(item.as_str()).join(run),
            endpoint: format!(
                "{}/work_items/{item}/extensions/si.arig.matara.github/token",
                url.trim_end_matches('/')
            ),
            bearer,
        })
    }

    fn mint(&self) -> Result<Mint> {
        // curl reads the bearer from its pipe. Redirects and user curl config stay disabled.
        let mut request = command("/usr/bin/curl")
            .args([
                "-q",
                "--silent",
                "--globoff",
                "--max-time",
                "30",
                "--max-filesize",
                "65536",
                "--proto",
                "=http,https",
                "--header",
                "@-",
                "--request",
                "POST",
                "--write-out",
                "\n%{content_type}\n%{http_code}",
                "--url",
                &self.endpoint,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("could not start curl for the Matara credential request")?;
        let sent = writeln!(
            request.stdin.take().expect("curl stdin is piped"),
            "Authorization: Bearer {}",
            self.bearer
        );
        let output = request.wait_with_output()?;
        ensure!(
            sent.is_ok() && output.status.success(),
            "could not reach Matara for a GitHub credential"
        );
        let mut parts = output.stdout.rsplitn(3, |b| *b == b'\n');
        let (Some(status), Some(content_type), Some(body)) =
            (parts.next(), parts.next(), parts.next())
        else {
            bail!("invalid Matara credential response");
        };
        match status {
            b"200" => Credential::parse(body).map(Mint::Issued),
            b"401" => Ok(Mint::Stopped(
                "Matara rejected the Work Item bearer (HTTP 401)",
            )),
            b"409" if item_ended(body) => Ok(Mint::Stopped("the Matara Work Item ended")),
            _ => {
                // Matara relays the Extension's media type. Only surface its actionable refusals.
                if matches!(status, b"400" | b"409")
                    && content_type == REFUSAL_CONTENT_TYPE
                    && let Ok(reason) = std::str::from_utf8(body)
                    && !reason.trim().is_empty()
                    && !reason.chars().any(char::is_control)
                {
                    bail!("{reason}");
                }
                let status = std::str::from_utf8(status).unwrap_or("unknown");
                bail!(
                    "credential request failed (HTTP {status}). Check the Extension connection and Station grant"
                );
            }
        }
    }

    fn gh(&self) -> Command {
        let mut gh = command("/usr/bin/gh");
        gh.env("GH_CONFIG_DIR", &self.dir)
            .env("GH_HOST", HOST)
            .env("GH_PROMPT_DISABLED", "1")
            .env_remove("GH_PATH")
            .env_remove("GH_DEBUG");
        gh
    }
}

enum Mint {
    Issued(Credential),
    Stopped(&'static str),
}

#[derive(Deserialize)]
struct Credential {
    token: String,
    expires_at: String,
    commit_email: String,
}

impl Credential {
    fn parse(body: &[u8]) -> Result<Self> {
        let credential: Self =
            serde_json::from_slice(body).context("invalid Matara credential response")?;
        credential.expiry()?;
        credential.login()?;
        ensure!(
            !credential.token.is_empty() && credential.token.bytes().all(|b| b.is_ascii_graphic()),
            "invalid GitHub token in credential response"
        );
        Ok(credential)
    }

    fn expiry(&self) -> Result<OffsetDateTime> {
        OffsetDateTime::parse(&self.expires_at, &Rfc3339).context("invalid GitHub token expiry")
    }

    fn login(&self) -> Result<&str> {
        let email = self
            .commit_email
            .strip_suffix("@users.noreply.github.com")
            .context("invalid GitHub bot email")?;
        let (id, login) = email.split_once('+').context("invalid GitHub bot email")?;
        let slug = login
            .strip_suffix("[bot]")
            .context("invalid GitHub bot email")?;
        ensure!(
            !id.is_empty()
                && id.bytes().all(|b| b.is_ascii_digit())
                && !slug.is_empty()
                && slug.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
            "invalid GitHub bot email"
        );
        Ok(login)
    }

    fn install(&self, dir: &Path) -> Result<()> {
        ensure!(
            self.expiry()? > OffsetDateTime::now_utc(),
            "GitHub token already expired"
        );
        // JSON string quoting is also valid for these YAML scalars.
        let user = serde_json::to_string(self.login()?)?;
        let token = serde_json::to_string(&self.token)?;
        let hosts = format!(
            "{HOST}:\n    user: {user}\n    oauth_token: {token}\n    git_protocol: https\n"
        );
        atomic_write(dir, "hosts.yml", &hosts).context("could not install the private gh login")
    }
}

fn setup(override_name: Option<&str>) -> Result<()> {
    let station = Station::from_env()?;
    let name = match override_name {
        Some(name) => name.to_owned(),
        None => default_name()?,
    };
    ensure!(
        !name.trim().is_empty() && !name.contains(['\n', '\r', '\0']),
        "invalid Git commit name"
    );

    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&station.dir)
        .context("could not create the private gh config directory")?;
    let metadata = station.dir.symlink_metadata()?;
    ensure!(
        metadata.is_dir() && metadata.mode() & 0o777 == 0o700,
        "gh config directory must be a private directory with mode 0700"
    );

    // Serialize setup, including repeated calls that only reconfigure the identity.
    let setup_lock = open_lock(&station.dir, "setup.lock")?;
    setup_lock.lock()?;
    let worker_lock = open_lock(&station.dir, "renew.lock")?;
    let (email, worker) = match worker_lock.try_lock() {
        Ok(()) => {
            let credential = match station.mint()? {
                Mint::Issued(credential) => credential,
                Mint::Stopped(reason) => bail!("{reason}"),
            };
            credential.install(&station.dir)?;
            atomic_write(&station.dir, "commit-email", &credential.commit_email)?;
            (
                credential.commit_email,
                Some((worker_lock, credential.expires_at)),
            )
        }
        Err(TryLockError::WouldBlock) => {
            (fs::read_to_string(station.dir.join("commit-email"))?, None)
        }
        Err(TryLockError::Error(error)) => return Err(error.into()),
    };

    run_tool(
        station.gh().args(["auth", "setup-git", "--hostname", HOST]),
        "could not configure stock gh as the Git HTTPS credential helper",
    )?;
    for (key, value) in [("user.name", name.as_str()), ("user.email", email.as_str())] {
        run_tool(
            command("/usr/bin/git").args(["config", "--global", "--", key, value]),
            "could not configure the Git commit identity",
        )?;
    }
    let config = station
        .dir
        .to_str()
        .context("gh config directory is not UTF-8")?;
    ensure!(
        !config.contains(['\n', '\r']),
        "invalid gh config directory"
    );
    let exports = format!(
        "GH_CONFIG_DIR={config}\nGH_HOST={HOST}\nGH_TOKEN=\nGITHUB_TOKEN=\n\
         GIT_AUTHOR_NAME={name}\nGIT_COMMITTER_NAME={name}\n\
         GIT_AUTHOR_EMAIL={email}\nGIT_COMMITTER_EMAIL={email}\n"
    );
    OpenOptions::new()
        .append(true)
        .open(required("MATARA_ENV_FILE")?)
        .and_then(|mut file| file.write_all(exports.as_bytes()))
        .context("could not export credentials configuration and Git identity to the harness")?;

    if let Some((lock, expiry)) = worker {
        // The worker inherits the locked file description on stdin and holds it until exit.
        // It stays in the runner's setup process group but inherits none of setup's stdio.
        command(env::current_exe()?)
            .env("MATARA_TOKEN", &station.bearer)
            .args(["--renew", &expiry])
            .stdin(Stdio::from(lock))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("could not start the GitHub credential renewer")?;
    }
    Ok(())
}

fn renew(initial_expiry: &str) -> Result<()> {
    let station = Station::from_env()?;
    let mut expiry = OffsetDateTime::parse(initial_expiry, &Rfc3339)?;
    let mut attempt = expiry - RENEW_BEFORE;
    let mut installed = true;
    loop {
        let now = OffsetDateTime::now_utc();
        if installed && now >= expiry {
            match fs::remove_file(station.dir.join("hosts.yml")) {
                Ok(()) => installed = false,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => installed = false,
                Err(_) => {}
            }
        }
        if now >= attempt {
            match station.mint() {
                Ok(Mint::Stopped(_)) => return Ok(()),
                Ok(Mint::Issued(credential)) => {
                    let refreshed = credential.expiry()?;
                    if refreshed > expiry && credential.install(&station.dir).is_ok() {
                        expiry = refreshed;
                        installed = true;
                        attempt = expiry - RENEW_BEFORE;
                        if attempt > OffsetDateTime::now_utc() {
                            continue;
                        }
                    }
                }
                Err(_) => {}
            }
            attempt = OffsetDateTime::now_utc() + RETRY_AFTER;
        }
        // Recheck wall-clock deadlines regularly, including after a frozen container thaws.
        thread::sleep(Duration::from_secs(1));
    }
}

fn item_ended(body: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(body).is_ok_and(|json| {
        matches!(
            json["errors"]["detail"].as_str(),
            Some(
                "The Work Item ended. No request was sent."
                    | "The Work Item ended after dispatch. The call may have run."
            )
        )
    })
}

fn required(name: &str) -> Result<String> {
    let value = env::var(name).ok().filter(|value| !value.is_empty());
    value.with_context(|| format!("{name} is required"))
}

fn default_name() -> Result<String> {
    let floor = required("MATARA_FLOOR_NAME")?;
    let slug: String = floor
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_lowercase();
    let slug = if slug.is_empty() { "floor" } else { &slug };
    let revision = required("MATARA_REVISION")?;
    let station = required("MATARA_STATION_NAME")?;
    Ok(format!("{slug}-r{revision}-{station}"))
}

fn open_lock(dir: &Path, name: &str) -> Result<File> {
    OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(dir.join(name))
        .with_context(|| format!("could not open {name}"))
}

fn atomic_write(dir: &Path, name: &str, contents: &str) -> Result<()> {
    let mut file = NamedTempFile::new_in(dir)?;
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(contents.as_bytes())?;
    file.persist(dir.join(name))?;
    Ok(())
}

fn command(program: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(program);
    command
        .env_remove("MATARA_TOKEN")
        .env_remove("GH_TOKEN")
        .env_remove("GITHUB_TOKEN");
    command
}

fn run_tool(tool: &mut Command, error: &str) -> Result<()> {
    let status = tool
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context(error.to_owned())?;
    ensure!(status.success(), "{error}");
    Ok(())
}
