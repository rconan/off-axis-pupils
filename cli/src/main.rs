//! GMT off-axis exit-pupil masks, computed on AWS Batch
//!
//! ```shell
//! off-axis-pupils configure --api-url <url> --client-id <id>   # once, from your administrator
//! off-axis-pupils login                                        # once, then every ~30 days
//! off-axis-pupils run --fields 0,6,8,10 --axes x,y             # submit, wait and download
//! ```

use std::{
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, anyhow, bail};
use clap::{Args, Parser, Subcommand};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Parser)]
#[command(version, about = "GMT off-axis exit-pupil masks, computed on AWS Batch")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Save the API settings (given by your administrator)
    Configure {
        /// API endpoint, e.g. https://xxxx.execute-api.us-west-2.amazonaws.com
        #[arg(long)]
        api_url: String,
        /// Cognito app client id
        #[arg(long)]
        client_id: String,
        /// Cognito region
        #[arg(long, default_value = "us-west-2")]
        region: String,
    },
    /// Sign in with your email and password
    Login {
        #[arg(long)]
        email: Option<String>,
    },
    /// Forget the saved sign-in
    Logout,
    /// Submit a job and print its id
    Submit(Request),
    /// Print the status of a job
    Status { id: String },
    /// Download the results of a job
    Fetch {
        id: String,
        #[command(flatten)]
        download: Download,
    },
    /// Submit a job, wait for it and download the results
    Run {
        #[command(flatten)]
        request: Request,
        #[command(flatten)]
        download: Download,
    },
}

#[derive(Args, Serialize)]
struct Request {
    /// Zenith angles [arcmin], 0 is on-axis
    #[arg(long, value_delimiter = ',', default_value = "0,6,8,10")]
    fields: Vec<f64>,
    /// Off-axis directions: x (azimuth 0deg) and/or y (azimuth 90deg)
    #[arg(long, value_delimiter = ',', default_value = "x,y")]
    axes: Vec<String>,
    /// Pupil sampling [pixel] over 25.5m
    #[arg(long, default_value_t = 1001)]
    n_px: u32,
}

#[derive(Args)]
struct Download {
    /// Output directory [default: pupils/<id>]
    #[arg(long, short)]
    out: Option<PathBuf>,
    /// Return immediately if the job is not complete instead of waiting for it
    #[arg(long)]
    no_wait: bool,
    /// Give up waiting after this many minutes
    #[arg(long, default_value_t = 30)]
    timeout: u64,
}

#[derive(Serialize, Deserialize)]
struct Config {
    api_url: String,
    client_id: String,
    region: String,
}

#[derive(Serialize, Deserialize)]
struct Tokens {
    id_token: String,
    refresh_token: String,
    /// id token expiry, unix seconds
    expires_at: u64,
}

fn dir() -> anyhow::Result<PathBuf> {
    Ok(dirs::config_dir()
        .ok_or_else(|| anyhow!("no config directory"))?
        .join("off-axis-pupils"))
}

fn read<T: for<'de> Deserialize<'de>>(file: &str) -> anyhow::Result<Option<T>> {
    let path = dir()?.join(file);
    match fs::read(&path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Writes a private file (the tokens are credentials)
fn write<T: Serialize>(file: &str, value: &T) -> anyhow::Result<()> {
    let dir = dir()?;
    fs::create_dir_all(&dir)?;
    let path = dir.join(file);
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut f = options.open(&path)?;
    // also for a file created before
    #[cfg(unix)]
    f.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    f.write_all(&serde_json::to_vec_pretty(value)?)?;
    Ok(())
}

/// Config from the environment (OAP_API_URL, OAP_CLIENT_ID, OAP_REGION) or the saved one
fn config() -> anyhow::Result<Config> {
    let saved: Option<Config> = read("config.json")?;
    let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
    let (api_url, client_id, region) = (
        var("OAP_API_URL").or_else(|| saved.as_ref().map(|c| c.api_url.clone())),
        var("OAP_CLIENT_ID").or_else(|| saved.as_ref().map(|c| c.client_id.clone())),
        var("OAP_REGION")
            .or_else(|| saved.as_ref().map(|c| c.region.clone()))
            .unwrap_or_else(|| "us-west-2".into()),
    );
    match (api_url, client_id) {
        (Some(api_url), Some(client_id)) => Ok(Config {
            api_url: api_url.trim_end_matches('/').into(),
            client_id,
            region,
        }),
        _ => bail!(
            "not configured, run `off-axis-pupils configure --api-url <url> --client-id <id>`"
        ),
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

fn prompt(label: &str) -> anyhow::Result<String> {
    eprint!("{label}: ");
    io::stderr().flush()?;
    let mut s = String::new();
    io::stdin().read_line(&mut s)?;
    Ok(s.trim().to_string())
}

/// Cognito user pool API, unauthenticated calls
struct Cognito<'a> {
    http: &'a Client,
    config: &'a Config,
}
impl Cognito<'_> {
    fn call(&self, action: &str, body: Value) -> anyhow::Result<Value> {
        // OAP_COGNITO_ENDPOINT is for tests against a mock server
        let endpoint = std::env::var("OAP_COGNITO_ENDPOINT").unwrap_or_else(|_| {
            format!("https://cognito-idp.{}.amazonaws.com/", self.config.region)
        });
        let r = self
            .http
            .post(endpoint)
            .header("content-type", "application/x-amz-json-1.1")
            .header(
                "x-amz-target",
                format!("AWSCognitoIdentityProviderService.{action}"),
            )
            .body(body.to_string())
            .send()?;
        let ok = r.status().is_success();
        let v: Value = r.json().context("invalid Cognito response")?;
        if !ok {
            let kind = v["__type"].as_str().unwrap_or("error");
            let msg = v["message"].as_str().unwrap_or("");
            bail!("{kind}: {msg}");
        }
        Ok(v)
    }
    fn tokens(v: &Value, refresh_token: Option<&str>) -> anyhow::Result<Tokens> {
        let r = &v["AuthenticationResult"];
        Ok(Tokens {
            id_token: r["IdToken"]
                .as_str()
                .ok_or_else(|| anyhow!("no id token in the Cognito response"))?
                .into(),
            refresh_token: r["RefreshToken"]
                .as_str()
                .or(refresh_token)
                .ok_or_else(|| anyhow!("no refresh token in the Cognito response"))?
                .into(),
            expires_at: now() + r["ExpiresIn"].as_u64().unwrap_or(3600),
        })
    }
    fn login(&self, email: &str, password: &str) -> anyhow::Result<Tokens> {
        let mut v = self.call(
            "InitiateAuth",
            json!({"AuthFlow": "USER_PASSWORD_AUTH", "ClientId": self.config.client_id,
                   "AuthParameters": {"USERNAME": email, "PASSWORD": password}}),
        )?;
        if v["ChallengeName"] == "NEW_PASSWORD_REQUIRED" {
            eprintln!("First sign-in: choose a new password (at least 12 characters)");
            let new = rpassword::prompt_password("New password: ")?;
            if new != rpassword::prompt_password("Repeat new password: ")? {
                bail!("the passwords differ");
            }
            v = self.call(
                "RespondToAuthChallenge",
                json!({"ChallengeName": "NEW_PASSWORD_REQUIRED", "ClientId": self.config.client_id,
                       "Session": v["Session"],
                       "ChallengeResponses": {"USERNAME": email, "NEW_PASSWORD": new}}),
            )?;
        } else if let Some(c) = v["ChallengeName"].as_str() {
            bail!("unsupported sign-in challenge {c}");
        }
        Self::tokens(&v, None)
    }
    fn refresh(&self, refresh_token: &str) -> anyhow::Result<Tokens> {
        let v = self.call(
            "InitiateAuth",
            json!({"AuthFlow": "REFRESH_TOKEN_AUTH", "ClientId": self.config.client_id,
                   "AuthParameters": {"REFRESH_TOKEN": refresh_token}}),
        )?;
        Self::tokens(&v, Some(refresh_token))
    }
}

struct Api {
    http: Client,
    config: Config,
}
impl Api {
    fn new() -> anyhow::Result<Self> {
        Ok(Self {
            http: Client::builder().timeout(Duration::from_secs(120)).build()?,
            config: config()?,
        })
    }
    fn cognito(&self) -> Cognito<'_> {
        Cognito {
            http: &self.http,
            config: &self.config,
        }
    }
    /// A valid id token, refreshed if needed
    fn token(&self) -> anyhow::Result<String> {
        let Some(tokens) = read::<Tokens>("tokens.json")? else {
            bail!("not signed in, run `off-axis-pupils login`");
        };
        if tokens.expires_at > now() + 60 {
            return Ok(tokens.id_token);
        }
        let tokens = self
            .cognito()
            .refresh(&tokens.refresh_token)
            .context("the sign-in expired, run `off-axis-pupils login`")?;
        write("tokens.json", &tokens)?;
        Ok(tokens.id_token)
    }
    fn send(&self, req: reqwest::blocking::RequestBuilder) -> anyhow::Result<Value> {
        let r = req.bearer_auth(self.token()?).send()?;
        let code = r.status();
        let v: Value = r.json().unwrap_or(Value::Null);
        if !code.is_success() {
            let msg = v["error"]
                .as_str()
                .or(v["message"].as_str())
                .unwrap_or("");
            bail!("{code}: {msg}");
        }
        Ok(v)
    }
    fn submit(&self, request: &Request) -> anyhow::Result<Value> {
        self.send(
            self.http
                .post(format!("{}/jobs", self.config.api_url))
                .json(request),
        )
    }
    fn status(&self, id: &str) -> anyhow::Result<Value> {
        self.send(self.http.get(format!("{}/jobs/{id}", self.config.api_url)))
    }
}

fn str(v: &Value) -> &str {
    v.as_str().unwrap_or("?")
}

fn fetch(api: &Api, id: &str, download: &Download) -> anyhow::Result<()> {
    let start = Instant::now();
    let mut last = String::new();
    let job = loop {
        let job = api.status(id)?;
        let status = str(&job["status"]).to_string();
        if status != last {
            eprintln!("[{:>4}s] {id}: {status}", start.elapsed().as_secs());
            last = status.clone();
        }
        match status.as_str() {
            "SUCCEEDED" => break job,
            "FAILED" => bail!(
                "job {id} failed: {} (submitting the same request again retries it)",
                job["reason"].as_str().unwrap_or("no reason given")
            ),
            _ if download.no_wait => bail!("job {id} is {status}, not complete yet"),
            _ if start.elapsed() > Duration::from_secs(60 * download.timeout) => {
                bail!("job {id} still {status} after {}mn", download.timeout)
            }
            // a GPU instance takes a few minutes to start
            _ => thread::sleep(Duration::from_secs(15)),
        }
    };
    let out = download
        .out
        .clone()
        .unwrap_or_else(|| Path::new("pupils").join(id));
    fs::create_dir_all(&out)?;
    let files = job["files"].as_array().cloned().unwrap_or_default();
    for f in &files {
        let name = str(&f["name"]);
        if name.is_empty() || name.contains(['/', '\\']) || name.starts_with('.') {
            bail!("unexpected file name {name:?}");
        }
        // presigned url: no Authorization header
        let bytes = api
            .http
            .get(str(&f["url"]))
            .send()?
            .error_for_status()?
            .bytes()?;
        fs::write(out.join(name), &bytes)?;
    }
    eprintln!("{} files in {}", files.len(), out.display());
    if let Some(fields) = job["manifest"]["fields"].as_array() {
        println!("{:<20} {:>10}", "field", "area [m²]");
        for f in fields {
            println!(
                "{:<20} {:>10.2}",
                str(&f["name"]).trim_start_matches("pupil_"),
                f["area_m2"].as_f64().unwrap_or(f64::NAN)
            );
        }
    }
    Ok(())
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Configure {
            api_url,
            client_id,
            region,
        } => {
            let config = Config {
                api_url: api_url.trim_end_matches('/').into(),
                client_id,
                region,
            };
            write("config.json", &config)?;
            eprintln!("saved {}", dir()?.join("config.json").display());
        }
        Command::Login { email } => {
            let api = Api::new()?;
            let email = match email {
                Some(e) => e,
                None => prompt("Email")?,
            };
            let password = rpassword::prompt_password("Password: ")?;
            let tokens = api.cognito().login(&email, &password)?;
            write("tokens.json", &tokens)?;
            eprintln!("signed in as {email}");
        }
        Command::Logout => match fs::remove_file(dir()?.join("tokens.json")) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
            _ => eprintln!("signed out"),
        },
        Command::Submit(request) => {
            let job = Api::new()?.submit(&request)?;
            eprintln!("{}", str(&job["status"]));
            println!("{}", str(&job["id"]));
        }
        Command::Status { id } => {
            let mut job = Api::new()?.status(&id)?;
            // the presigned urls are long and short-lived
            if let Some(files) = job.get_mut("files").and_then(Value::as_array_mut) {
                for f in files.iter_mut().filter_map(Value::as_object_mut) {
                    f.remove("url");
                }
            }
            println!("{}", serde_json::to_string_pretty(&job)?);
        }
        Command::Fetch { id, download } => fetch(&Api::new()?, &id, &download)?,
        Command::Run { request, download } => {
            let api = Api::new()?;
            let job = api.submit(&request)?;
            let id = str(&job["id"]).to_string();
            eprintln!("job {id}: {}", str(&job["status"]));
            fetch(&api, &id, &download)?;
        }
    }
    Ok(())
}
