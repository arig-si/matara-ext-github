use std::{
    cell::RefCell,
    collections::HashMap,
    fs,
    io::{self, Write},
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, LazyLock, Mutex},
};

use axum::{
    Json, Router,
    extract::Path as UrlPath,
    routing::{get, post},
};
use futures_util::{SinkExt, StreamExt};
use rand::{SeedableRng, rngs::StdRng};
use rsa::{RsaPrivateKey, pkcs1::EncodeRsaPrivateKey};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{io::AsyncWriteExt, net::TcpListener, net::TcpStream, process::Command};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Error as WsError, Message, client::IntoClientRequest},
};

use crate::{Service, Store, github::GitHub, router, storage::App};

const EXTENSION_KEY: &str = "abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG";
const OWNER_KEY: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789abcdefg";
const WORKBENCH: &str = "wb_01h455vb4pex5vsknk084sn02q";

async fn serve(router: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    address
}

async fn fake_github() -> String {
    let minted = Arc::new(Mutex::new(0));
    let router = Router::new()
        .route(
            "/repos/{owner}/{repo}/installation",
            get(
                |UrlPath((owner, _)): UrlPath<(String, String)>| async move {
                    Json(json!({
                        "id": 1,
                        "account": {"id": 2, "login": owner},
                        "target_type": "Organization",
                        "suspended_at": null,
                        "permissions": {"contents": "write"}
                    }))
                },
            ),
        )
        .route(
            "/app/installations/1/access_tokens",
            post(move |Json(body): Json<Value>| async move {
                if body.get("repository_ids").is_none() {
                    return Json(
                        json!({"token": "metadata", "expires_at": "2099-01-01T00:00:00Z"}),
                    );
                }
                let mut minted = minted.lock().unwrap();
                *minted += 1;
                Json(json!({
                    "token": format!("ghs_secret_{minted}"),
                    "expires_at": "2099-01-01T00:00:00Z"
                }))
            }),
        )
        .route(
            "/installation/repositories",
            get(|| async {
                Json(json!({"repositories": [{"id": 17, "full_name": "arig-si/matara"}]}))
            }),
        )
        .route("/users/{login}", get(|| async { Json(json!({"id": 79})) }));
    format!("http://{}", serve(router).await)
}

fn capture_log() {
    static SUBSCRIBER: LazyLock<()> = LazyLock::new(|| {
        tracing::subscriber::set_global_default(
            tracing_subscriber::fmt()
                .with_ansi(false)
                .with_writer(|| Log)
                .finish(),
        )
        .unwrap();
    });
    LazyLock::force(&SUBSCRIBER);
}

fn logged() -> String {
    LOG.with_borrow(|log| String::from_utf8(log.clone()).unwrap())
}

async fn extension() -> (TempDir, String) {
    capture_log();
    let data = tempfile::tempdir().unwrap();
    let mut state = Service::new(
        EXTENSION_KEY.to_owned(),
        OWNER_KEY.to_owned(),
        "http://127.0.0.1:32101",
        Store::open(data.path()).unwrap(),
    )
    .unwrap();
    state.github = GitHub::new(&fake_github().await).unwrap();
    let pem = RsaPrivateKey::new(&mut StdRng::seed_from_u64(37), 2048)
        .unwrap()
        .to_pkcs1_pem(Default::default())
        .unwrap()
        .to_string();
    let conversion = json!({"id": 48, "slug": "matara-test", "name": "Matara Test", "pem": pem});
    *state.app.lock().await =
        Some(App::from_conversion(serde_json::from_value(conversion).unwrap()).unwrap());
    let address = serve(router(Arc::new(state))).await;
    (data, format!("ws://{address}/matara"))
}

async fn dial(url: &str, key: &str) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>, WsError> {
    let mut request = url.into_client_request().unwrap();
    request
        .headers_mut()
        .insert("authorization", format!("Bearer {key}").parse().unwrap());
    connect_async(request).await.map(|(socket, _)| socket)
}

struct Workbench {
    home: TempDir,
    path: PathBuf,
    pins: Option<String>,
}

impl Workbench {
    fn new(tools: &[(&str, &str)]) -> Self {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("bin");
        fs::create_dir(&path).unwrap();
        for tool in [
            "sh",
            "uname",
            "mktemp",
            "rm",
            "mkdir",
            "mv",
            "cp",
            "gzip",
            "tar",
            "sha256sum",
            "cat",
        ] {
            let found = ["/bin", "/usr/bin", "/sbin"]
                .iter()
                .map(|directory| Path::new(directory).join(tool))
                .find(|candidate| candidate.exists());
            if let Some(found) = found {
                symlink(found, path.join(tool)).unwrap();
            }
        }
        for (name, script) in tools {
            let tool = path.join(name);
            fs::write(&tool, format!("#!/bin/sh\n{script}\n")).unwrap();
            fs::set_permissions(&tool, fs::Permissions::from_mode(0o755)).unwrap();
        }
        Self {
            home,
            path,
            pins: None,
        }
    }

    fn usual() -> Self {
        let record = |name| format!("echo \"{name} $*\" >>\"$HOME/commands\"");
        let (git, gh) = (record("git"), record("gh"));
        Self::new(&[("git", &git), ("gh", &gh), ("curl", "exit 1")])
    }

    fn read(&self, file: &str) -> String {
        fs::read_to_string(self.home.path().join(file)).unwrap_or_default()
    }

    async fn run(&self, params: &Value) -> Value {
        let env: HashMap<String, String> = serde_json::from_value(params["env"].clone()).unwrap();
        let mut child = Command::new(self.path.join("sh"))
            .arg("-s")
            .env_clear()
            .env("HOME", self.home.path())
            .env("PATH", &self.path)
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut script = params["stdin"].as_str().unwrap().to_owned();
        if let Some(pin) = &self.pins {
            for pinned in script.clone().split_whitespace() {
                if let Some(sum) = pinned.strip_prefix("sum=") {
                    script = script.replace(sum, pin);
                }
            }
        }
        stdin.write_all(script.as_bytes()).await.unwrap();
        drop(stdin);
        let output = child.wait_with_output().await.unwrap();
        json!({
            "exitCode": output.status.code().unwrap(),
            "stdout": String::from_utf8_lossy(&output.stdout),
            "stderr": String::from_utf8_lossy(&output.stderr),
            "truncated": false
        })
    }
}

struct Matara {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
    workbench: Workbench,
    gone: bool,
    sent: Vec<Value>,
}

impl Matara {
    async fn connect(url: &str, workbench: Workbench) -> Self {
        let mut matara = Self {
            socket: dial(url, EXTENSION_KEY).await.unwrap(),
            workbench,
            gone: false,
            sent: Vec::new(),
        };
        let answer = matara
            .call(
                "initialize",
                json!({"protocolVersion": 1, "extension": {"identifier": "si.arig.matara.github"}}),
            )
            .await;
        assert_eq!(
            answer["result"],
            json!({"protocolVersion": 1, "hooks": ["workbench/prepare"]})
        );
        matara
    }

    async fn send(&mut self, message: Value) {
        self.socket
            .send(Message::Text(message.to_string().into()))
            .await
            .unwrap();
    }

    async fn receive(&mut self) -> Value {
        loop {
            match self.socket.next().await.unwrap().unwrap() {
                Message::Text(text) => return serde_json::from_str(&text).unwrap(),
                Message::Close(frame) => return json!({"close": u16::from(frame.unwrap().code)}),
                _ => {}
            }
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc": "2.0", "id": 40, "method": method, "params": params}))
            .await;
        loop {
            let message = self.receive().await;
            if message.get("method").is_none() {
                assert_eq!(message["id"], 40);
                return message;
            }
            let mut answer = json!({"jsonrpc": "2.0", "id": message["id"]});
            match message["method"].as_str().unwrap() {
                "workbench/exec" if self.gone => {
                    answer["error"] = json!({"code": -32004, "message": "Unknown Workbench"});
                }
                "workbench/exec" => {
                    answer["result"] = self.workbench.run(&message["params"]).await;
                }
                "timer/create" => answer["result"] = json!({"timerId": "tmr_1"}),
                other => panic!("unexpected {other}"),
            }
            self.sent.push(message);
            self.send(answer).await;
        }
    }

    async fn prepare(&mut self, configuration: Value) -> Value {
        self.call(
            "workbench/prepare",
            json!({
                "workbenchId": WORKBENCH,
                "workItemId": "wi_01mah05gpkee09sd7rv8rt9rg5",
                "workOrderId": "wo_01mah05gpkfdq9ka5tyg1zdbk8",
                "floor": {"id": "flr_01h455vb4pex5vsknk084sn02q", "name": "Story Room!"},
                "revision": {"id": "rev_01h455vb4pex5vsknk084sn02q", "number": 2},
                "station": "story-writer",
                "harness": "claude-code",
                "configuration": configuration
            }),
        )
        .await
    }

    fn requests(&self, method: &str) -> Vec<&Value> {
        self.sent
            .iter()
            .filter(|message| message["method"] == method)
            .map(|message| &message["params"])
            .collect()
    }
}

fn grant() -> Value {
    json!({"repositories": ["arig-si/matara"], "permissions": {"contents": "write"}})
}

thread_local! {
    static LOG: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

struct Log;

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        LOG.with_borrow_mut(|log| Write::write(log, bytes))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_wrong_key_is_refused() {
    let (_data, url) = extension().await;
    for key in [OWNER_KEY, "wrong"] {
        let Err(WsError::Http(response)) = dial(&url, key).await else {
            panic!("connected with a wrong key");
        };
        assert_eq!(response.status(), 401);
    }
}

#[tokio::test]
async fn another_protocol_version_and_unknown_methods_are_refused() {
    let (_data, url) = extension().await;
    let mut matara = Matara::connect(&url, Workbench::usual()).await;
    let answer = matara.call("workbench/polish", json!({})).await;
    assert_eq!(answer["error"]["code"], -32601);

    matara.socket = dial(&url, EXTENSION_KEY).await.unwrap();
    let answer = matara
        .call("initialize", json!({"protocolVersion": 2}))
        .await;
    assert_eq!(answer["error"]["code"], -32000);
    assert_eq!(matara.receive().await, json!({"close": 1000}));
}

#[tokio::test]
async fn an_empty_configuration_needs_nothing() {
    let (_data, url) = extension().await;
    let mut matara = Matara::connect(&url, Workbench::usual()).await;
    assert_eq!(matara.prepare(json!({})).await["result"], json!({}));
    assert!(matara.sent.is_empty());
}

#[tokio::test]
async fn a_workbench_is_set_up_renewed_and_forgotten_when_gone() {
    let (_data, url) = extension().await;
    let mut matara = Matara::connect(&url, Workbench::usual()).await;

    assert_eq!(matara.prepare(grant()).await["result"], json!({}));
    let hosts = matara.workbench.read(".config/gh/hosts.yml");
    assert!(hosts.contains("oauth_token: \"ghs_secret_1\""), "{hosts}");
    assert!(hosts.contains("user: \"matara-test[bot]\""), "{hosts}");
    let mode = fs::metadata(matara.workbench.home.path().join(".config/gh/hosts.yml"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    assert_eq!(
        matara.workbench.read("commands"),
        "gh auth setup-git --hostname github.com\n\
         git config --global user.name story-room-r2-story-writer\n\
         git config --global user.email 79+matara-test[bot]@users.noreply.github.com\n"
    );
    let timer = matara.requests("timer/create")[0].clone();
    assert_eq!(
        timer["payload"],
        json!({"workbenchId": WORKBENCH, "configuration": grant()})
    );
    let at = time::OffsetDateTime::parse(
        timer["at"].as_str().unwrap(),
        &time::format_description::well_known::Rfc3339,
    )
    .unwrap();
    let ahead = (at - time::OffsetDateTime::now_utc()).whole_seconds();
    assert!((2900..=3000).contains(&ahead), "{ahead}");

    let fired = json!({"timerId": "tmr_1", "at": timer["at"], "payload": timer["payload"]});
    let answer = matara.call("timer/fired", fired.clone()).await;
    assert_eq!(answer["result"], json!({}));
    assert!(
        matara
            .workbench
            .read(".config/gh/hosts.yml")
            .contains("ghs_secret_2")
    );
    assert_eq!(matara.requests("timer/create").len(), 2);
    assert_eq!(matara.workbench.read("commands").lines().count(), 3);

    matara.gone = true;
    let mut next = fired;
    next["timerId"] = json!("tmr_2");
    let answer = matara.call("timer/fired", next).await;
    assert_eq!(answer["result"], json!({}));
    assert_eq!(matara.requests("timer/create").len(), 2);

    for params in matara.requests("workbench/exec") {
        assert_eq!(params["command"], json!(["sh", "-s"]));
        assert!(!params["stdin"].as_str().unwrap().contains("ghs_secret"));
    }
    let log = logged();
    assert!(log.contains("flr_01h455vb4pex5vsknk084sn02q"), "{log}");
    assert!(!log.contains("ghs_secret"), "{log}");
}

#[tokio::test]
async fn failures_are_errors_a_person_can_act_on() {
    let (_data, url) = extension().await;
    let leaky = "echo \"cannot use $(cat \"$HOME/.config/gh/hosts.yml\")\" >&2; exit 1";
    let workbench = Workbench::new(&[("git", "exit 0"), ("gh", leaky), ("curl", "exit 1")]);
    let mut matara = Matara::connect(&url, workbench).await;
    let answer = matara.prepare(grant()).await;
    let message = answer["error"]["message"].as_str().unwrap();
    assert!(
        message.starts_with("Setting up gh and Git failed in the Workbench: "),
        "{message}"
    );
    assert!(message.contains("[token]"), "{message}");
    assert!(!message.contains("ghs_secret"), "{message}");
    assert!(matara.requests("timer/create").is_empty());

    let answer = matara.prepare(json!({"repositories": []})).await;
    assert!(
        answer["error"]["message"]
            .as_str()
            .unwrap()
            .starts_with("The Station's configuration must have")
    );

    matara.gone = true;
    let answer = matara.prepare(grant()).await;
    assert_eq!(
        answer["error"],
        json!({"code": -32603, "message": "workbench/exec failed: Unknown Workbench"})
    );
    matara.gone = false;

    matara.workbench = Workbench::new(&[("curl", "exit 1")]);
    let answer = matara.prepare(grant()).await;
    assert!(
        answer["error"]["message"]
            .as_str()
            .unwrap()
            .contains("git is not in the Workbench image")
    );
}

fn downloading_workbench() -> Workbench {
    let download =
        "while [ $# -gt 0 ]; do [ \"$1\" = -o ] && cp \"$HOME/release.tar.gz\" \"$2\"; shift; done";
    let workbench = Workbench::new(&[("git", "exit 0"), ("curl", download)]);
    let release = tempfile::tempdir().unwrap();
    for arch in ["amd64", "arm64"] {
        let bin = release.path().join(format!("gh_2.108.0_linux_{arch}/bin"));
        fs::create_dir_all(&bin).unwrap();
        fs::write(
            bin.join("gh"),
            "#!/bin/sh\necho \"gh $*\" >>\"$HOME/commands\"\n",
        )
        .unwrap();
        fs::set_permissions(bin.join("gh"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let packed = std::process::Command::new("tar")
        .arg("-czf")
        .arg(workbench.home.path().join("release.tar.gz"))
        .arg("-C")
        .arg(release.path())
        .args(["gh_2.108.0_linux_amd64", "gh_2.108.0_linux_arm64"])
        .status()
        .unwrap();
    assert!(packed.success());
    workbench
}

#[tokio::test]
async fn gh_is_installed_when_the_checksum_matches() {
    let (_data, url) = extension().await;
    let mut workbench = downloading_workbench();
    let sum = std::process::Command::new(workbench.path.join("sha256sum"))
        .arg(workbench.home.path().join("release.tar.gz"))
        .output()
        .unwrap();
    let sum = String::from_utf8(sum.stdout).unwrap();
    workbench.pins = Some(sum.split_whitespace().next().unwrap().to_owned());
    let mut matara = Matara::connect(&url, workbench).await;
    let answer = matara.prepare(grant()).await;
    assert_eq!(answer["result"], json!({}), "{answer}");
    assert!(
        matara
            .workbench
            .read("commands")
            .contains("gh auth setup-git")
    );
}

#[tokio::test]
async fn gh_with_a_wrong_checksum_is_not_installed() {
    let (_data, url) = extension().await;
    let mut matara = Matara::connect(&url, downloading_workbench()).await;
    let answer = matara.prepare(grant()).await;
    let message = answer["error"]["message"].as_str().unwrap();
    assert!(message.contains("checksum"), "{message}");
    assert!(!matara.workbench.home.path().join(".local/bin/gh").exists());
}

#[tokio::test]
async fn a_missing_sha256sum_is_named() {
    let (_data, url) = extension().await;
    let workbench = Workbench::new(&[("git", "exit 0"), ("curl", "exit 1")]);
    fs::remove_file(workbench.path.join("sha256sum")).unwrap();
    let mut matara = Matara::connect(&url, workbench).await;
    let answer = matara.prepare(grant()).await;
    let message = answer["error"]["message"].as_str().unwrap();
    assert!(message.contains("sha256sum is not in"), "{message}");
}

#[tokio::test]
async fn a_timer_delivered_again_is_handled_once() {
    let (_data, url) = extension().await;
    let mut matara = Matara::connect(&url, Workbench::usual()).await;
    let fired = json!({
        "timerId": "tmr_1",
        "payload": {"workbenchId": WORKBENCH, "configuration": grant()}
    });
    for _ in 0..2 {
        let answer = matara.call("timer/fired", fired.clone()).await;
        assert_eq!(answer["result"], json!({}));
    }
    assert_eq!(matara.requests("workbench/exec").len(), 1);
    assert_eq!(matara.requests("timer/create").len(), 1);
}

#[tokio::test]
async fn unreadable_params_are_invalid() {
    let (_data, url) = extension().await;
    let mut matara = Matara::connect(&url, Workbench::usual()).await;
    for method in ["workbench/prepare", "timer/fired"] {
        let answer = matara.call(method, json!({})).await;
        assert_eq!(answer["error"]["code"], -32602);
    }
}
