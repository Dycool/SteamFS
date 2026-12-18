use anyhow::{Context, Result, bail, ensure};
use futures::{StreamExt, stream};
use std::{
    fs,
    io::{IsTerminal, Write},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant, UNIX_EPOCH},
};
use steamwire::{
    Config, EMsg, EResult, Error, SteamClient,
    cdn::{CdnClient, ChunkData, DepotManifest, Server},
    handlers::{apps::PicsRequest, auth::AuthSessionDetails, user::LogOnDetails},
    protos::steam::{CPlayerGetOwnedGamesRequest, CPlayerGetOwnedGamesResponse},
    types::kv::KeyValue,
};
use stellar_agent_windows_identity::{dpapi_protect, dpapi_unprotect};
use tokio::sync::Mutex;
use zeroize::Zeroizing;

pub fn home() -> Result<PathBuf> {
    Ok(
        PathBuf::from(std::env::var_os("LOCALAPPDATA").context("Missing LOCALAPPDATA")?)
            .join("SteamFS"),
    )
}
pub fn session_path() -> Result<PathBuf> {
    Ok(home()?.join("session.bin"))
}
fn qr(url: &str) {
    if let Ok(code) = qrcode::QrCode::new(url) {
        println!(
            "{}",
            code.render::<qrcode::render::unicode::Dense1x2>().build()
        );
    }
}

pub struct Content {
    pub depots: Vec<(Arc<Depot>, DepotManifest)>,
    pub executables: Vec<String>,
    pub restricted: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SignIn {
    Saved,
    Once,
    Remember,
}

fn credentials(path: &std::path::Path) -> Result<(String, Zeroizing<String>)> {
    let bytes = Zeroizing::new(dpapi_unprotect(&fs::read(path)?)?);
    let mut data: serde_json::Value = serde_json::from_slice(&bytes)?;
    let mut take = |key: &str| match data[key].take() {
        serde_json::Value::String(value) if !value.is_empty() => Ok(value),
        _ => bail!("Invalid saved login"),
    };
    Ok((take("Account")?, Zeroizing::new(take("Token")?)))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionEnd {
    SignedOut,
    Offline,
}
impl SessionEnd {
    fn from_result(code: EResult) -> Self {
        match code {
            EResult::Invalid
            | EResult::Fail
            | EResult::NoConnection
            | EResult::Timeout
            | EResult::Busy
            | EResult::ConnectFailed
            | EResult::RemoteDisconnect
            | EResult::RateLimitExceeded
            | EResult::AccountLoginDeniedThrottle
            | EResult::TryAnotherCM
            | EResult::ServiceUnavailable => Self::Offline,
            _ => Self::SignedOut,
        }
    }
    fn from_event(event: steamwire::Event) -> Option<Self> {
        use steamwire::{Event, protos::steam::CMsgClientLoggedOff};
        match event {
            Event::Message(p) if p.emsg == EMsg::ClientLoggedOff => {
                let code = p
                    .decode::<CMsgClientLoggedOff>()
                    .map_or(EResult::Invalid, |m| EResult(m.eresult()));
                Some(Self::from_result(code))
            }
            Event::Disconnected { .. } => Some(Self::Offline),
            _ => None,
        }
    }
    pub fn message(self) -> &'static str {
        match self {
            Self::SignedOut => "Steam ended this session. Sign in again to continue.",
            Self::Offline => "Lost the Steam connection. Check your network and mount again.",
        }
    }
}
pub type Status = tokio::sync::watch::Receiver<Option<SessionEnd>>;

// A logoff often arrives just before a socket disconnect. Preserve the first reason.
async fn monitor(
    mut events: steamwire::Events,
    signal: tokio::sync::watch::Sender<Option<SessionEnd>>,
) {
    while let Some(event) = events.recv().await {
        if let Some(reason) = SessionEnd::from_event(event) {
            signal.send_replace(Some(reason));
            return;
        }
    }
    signal.send_replace(Some(SessionEnd::Offline));
}

pub(crate) async fn while_signed_in<T>(
    status: &Status,
    operation: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    let mut watch = status.clone();
    if let Some(reason) = *watch.borrow() {
        bail!(reason.message())
    }
    tokio::select! {
        biased;
        _ = watch.changed() => bail!(watch.borrow().unwrap_or(SessionEnd::Offline).message()),
        result=operation=>result
    }
}

pub struct Session {
    pub status: Status,
    client: SteamClient,
    pub profile: String,
}
impl Session {
    pub fn connected(&self) -> bool {
        self.status.borrow().is_none() && self.client.is_logged_on() && self.client.is_connected()
    }

    pub async fn connect(method: SignIn, events: Option<&crate::gui::Reporter>) -> Result<Self> {
        // reqwest's provider-free rustls configuration needs a process provider.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let path = session_path()?;
        let renew = || {
            if let Some(tx) = events {
                let _ = tx.send(crate::gui::Event::Renew);
            }
        };
        let remembered = if method == SignIn::Saved {
            Some(credentials(&path).inspect_err(|_| renew()).context(
                "A saved SteamFS login is required. Sign in again or run steamfs-cli login.",
            )?)
        } else {
            None
        };
        let remember = method == SignIn::Remember;
        let (client, callbacks) = SteamClient::connect(Config::default()).await?;
        let (signal, status) = tokio::sync::watch::channel(None);
        tokio::spawn(monitor(callbacks, signal));
        let (username, token) = if let Some(auth) = remembered {
            auth
        } else {
            ensure!(
                events.is_some() || std::io::stdout().is_terminal(),
                "QR login requires a private terminal"
            );
            let mut session = client
                .begin_auth_session_via_qr(&AuthSessionDetails {
                    device_friendly_name: "SteamFS".into(),
                    persistent: remember,
                    ..Default::default()
                })
                .await?;
            let show = |url: &str| {
                if let Some(tx) = events {
                    if let Ok(code) = qrcode::QrCode::new(url) {
                        let _ = tx.send(crate::gui::Event::Code(code));
                    }
                } else {
                    qr(url)
                }
            };
            show(session.challenge_url());
            let tokens = session.wait(show).await?;
            (tokens.account_name, Zeroizing::new(tokens.refresh_token))
        };
        let logon = client
            .log_on(LogOnDetails {
                username: username.clone(),
                access_token: Some(token.to_string()),
                login_id: Some(std::process::id()),
                should_remember_password: method != SignIn::Once,
                ..Default::default()
            })
            .await
            .map_err(|e| {
                if method == SignIn::Saved && matches!(e, Error::Steam(code) if SessionEnd::from_result(code)==SessionEnd::SignedOut) {
                    renew();
                    anyhow::Error::from(e)
                        .context("Steam rejected the saved login. Sign in again to mount.")
                } else {
                    anyhow::Error::from(e)
                        .context("Steam sign-in failed. Check your connection and try again.")
                }
            })?;
        let id = logon.steam_id.as_u64();
        ensure!(id != 0, "Steam did not return an account");
        if remember {
            let plain = Zeroizing::new(serde_json::to_vec(&std::collections::BTreeMap::from([
                ("Account", username.as_str()),
                ("Token", token.as_str()),
            ]))?);
            fs::create_dir_all(home()?)?;
            let mut tmp = tempfile::NamedTempFile::new_in(home()?)?;
            tmp.write_all(&dpapi_protect(&plain)?)?;
            tmp.as_file().sync_all()?;
            tmp.persist(path)?;
        }
        Ok(Self {
            client,
            profile: id.to_string(),
            status,
        })
    }

    pub async fn games(&self) -> Result<Vec<(u32, String)>> {
        let response: CPlayerGetOwnedGamesResponse = self
            .client
            .call_service(
                "Player.GetOwnedGames#1",
                CPlayerGetOwnedGamesRequest {
                    steamid: Some(self.profile.parse()?),
                    include_appinfo: Some(true),
                    include_played_free_games: Some(true),
                    include_free_sub: Some(true),
                    skip_unvetted_apps: Some(false),
                    include_family_licenses: Some(true),
                    ..Default::default()
                },
            )
            .await?;
        Ok(response
            .games
            .into_iter()
            .filter(|g| g.appid() > 0)
            .map(|g| (g.appid() as u32, g.name().to_owned()))
            .collect())
    }

    pub async fn load(&self, app: u32, only: Option<u32>) -> Result<Content> {
        while_signed_in(&self.status, self.load_content(app, only)).await
    }
    async fn load_content(&self, app: u32, only: Option<u32>) -> Result<Content> {
        let metadata = async {
            let tokens = self.client.pics_get_access_tokens(&[app], &[]).await?;
            let access_token = tokens
                .app_access_tokens
                .iter()
                .find(|t| t.appid() == app)
                .map_or(0, |t| t.access_token());
            let info = self
                .client
                .pics_get_product_info(
                    &[PicsRequest {
                        id: app,
                        access_token,
                    }],
                    &[],
                )
                .await?;
            Ok::<_, steamwire::Error>(info)
        };
        // Server discovery is independent of the product info and depot keys.
        let (info, mut servers) =
            tokio::try_join!(metadata, self.client.get_servers_for_steam_pipe(None, None))?;
        let appinfo = &info.apps.get(&app).context("No app info")?.key_values;
        let depots = &appinfo["depots"];
        let executables = appinfo["config"]["launch"]
            .children()
            .iter()
            .filter(|item| {
                item["config"]["oslist"].as_str().is_none_or(|os| {
                    os.is_empty()
                        || os
                            .split(',')
                            .any(|v| v.trim().eq_ignore_ascii_case("windows"))
                })
            })
            .filter_map(|item| {
                item["executable"]
                    .as_str()
                    .map(|name| name.replace('/', "\\"))
            })
            .collect();
        let mut jobs = Vec::new();
        for entry in depots.children() {
            let Ok(id) = entry.name.parse::<u32>() else {
                continue;
            };
            if !only.map_or_else(|| base(entry), |n| n == id) {
                continue;
            }
            if let Some(gid) = entry["manifests"]["public"]["gid"]
                .as_u64()
                .filter(|g| *g != 0)
            {
                jobs.push((id, gid))
            }
        }
        ensure!(!jobs.is_empty(), "No matching public depots");
        let requested = jobs.len();
        servers.retain(|s| {
            s.is_https()
                && matches!(s.server_type.as_str(), "CDN" | "SteamCache")
                && !s.host.is_empty()
                && !s.vhost.is_empty()
                && (s.allowed_app_ids.is_empty() || s.allowed_app_ids.contains(&app))
        });
        servers.sort_by(|a, b| a.weighted_load.total_cmp(&b.weighted_load));
        let mut hosts = std::collections::HashSet::new();
        servers.retain(|s| hosts.insert(s.host.clone()));
        ensure!(!servers.is_empty(), "No authorized HTTPS content server");
        let http = reqwest::Client::builder()
            .tls_backend_rustls()
            .http1_only()
            .tcp_nodelay(true)
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let cdn = CdnClient::with_http_client(http);
        let mut loads = stream::iter(jobs)
            .map(|(id, gid)| {
                let client = self.client.clone();
                let servers = servers.clone();
                let cdn = cdn.clone();
                async move {
                    let key = match client.get_depot_decryption_key(id, app).await {
                        Ok(key) => key,
                        Err(Error::Steam(steamwire::EResult::AccessDenied)) if only.is_none() => {
                            eprintln!("Restricted depot {id} skipped");
                            return Ok(None);
                        }
                        Err(e) => return Err(e.into()),
                    };
                    let code = client
                        .get_manifest_request_code(id, app, gid, None, None)
                        .await?;
                    ensure!(code != 0, "Manifest access denied");
                    let depot = Arc::new(Depot {
                        status: self.status.clone(),
                        client,
                        id,
                        app,
                        key: Zeroizing::new(key),
                        tokens: Mutex::default(),
                        servers,
                        cdn,
                        routes: Default::default(),
                    });
                    let manifest = depot.manifest(gid, code).await?;
                    println!(
                        "App {app} depot {id} manifest {gid}, {} entries",
                        manifest.files.len()
                    );
                    Ok::<_, anyhow::Error>(Some((depot, manifest)))
                }
            })
            .buffered(4);
        let mut result = Vec::new();
        while let Some(item) = loads.next().await {
            if let Some(pair) = item? {
                result.push(pair)
            }
        }
        ensure!(!result.is_empty(), "No accessible depots");
        Ok(Content {
            restricted: requested - result.len(),
            depots: result,
            executables,
        })
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.client.disconnect();
    }
}

fn base(d: &KeyValue) -> bool {
    let c = &d["config"];
    let os = c["oslist"].as_str().unwrap_or("");
    (os.is_empty()
        || os
            .split(',')
            .any(|p| p.trim().eq_ignore_ascii_case("windows")))
        && matches!(c["osarch"].as_str(), None | Some("" | "64"))
        && matches!(c["language"].as_str(), None | Some("" | "english"))
        && !c["lowviolence"].as_bool().unwrap_or(false)
        && d["dlcappid"].as_u32().unwrap_or_default() == 0
        && d["depotfromapp"].as_u32().unwrap_or_default() == 0
}
pub struct Depot {
    status: Status,
    client: SteamClient,
    app: u32,
    pub id: u32,
    key: Zeroizing<Vec<u8>>,
    cdn: CdnClient,
    servers: Vec<Server>,
    tokens: Mutex<std::collections::HashMap<String, (u32, String)>>,
    routes: parking_lot::Mutex<Routes>,
}

#[derive(Default)]
struct Routes {
    lanes: [Lane; 4],
    clock: u64,
}
#[derive(Default)]
struct Lane {
    busy: usize,
    last: u64,
    estimate: f64,
}
impl Routes {
    fn select(&mut self, count: usize) -> usize {
        self.clock += 1;
        let score = |r: &Lane| {
            let cost = if self.clock - r.last > 128 && r.busy == 0 {
                0.0
            } else if r.estimate == 0.0 {
                35.0
            } else {
                r.estimate
            };
            cost * (1.0 + r.busy as f64 * 0.55)
        };
        let idx = (0..count.min(4))
            .min_by(|&i, &j| score(&self.lanes[i]).total_cmp(&score(&self.lanes[j])))
            .unwrap_or_default();
        let r = &mut self.lanes[idx];
        r.busy += 1;
        r.last = self.clock;
        idx
    }
    fn finish(&mut self, i: usize, elapsed: Duration, len: u32, ok: bool) {
        let r = &mut self.lanes[i];
        r.busy -= 1;
        let cost = (elapsed.as_secs_f64() * 1000.0 / (0.45 + 0.55 * len as f64 / 786432.0))
            .clamp(2.0, 250.0);
        r.estimate = if !ok {
            250.0
        } else if r.estimate == 0.0 {
            cost.min(65.0)
        } else {
            r.estimate + (cost - r.estimate) * if cost < r.estimate { 0.25 } else { 0.08 }
        };
    }
}

impl Depot {
    async fn token(&self, s: &Server, request: bool) -> Result<Option<String>> {
        let mut map = self.tokens.lock().await;
        if let Some((expires, token)) = map.get(&s.host)
            && u64::from(*expires) > UNIX_EPOCH.elapsed()?.as_secs() + 30
        {
            return Ok(Some(token.clone()));
        }
        if !request {
            return Ok(None);
        }
        let auth = self
            .client
            .get_cdn_auth_token(self.app, self.id, &s.host)
            .await?;
        map.insert(s.host.clone(), (auth.expiration, auth.token.clone()));
        Ok(Some(auth.token))
    }
    async fn manifest(&self, gid: u64, code: u64) -> Result<DepotManifest> {
        for s in self.servers.iter().take(3) {
            for retry in [false, true] {
                let token = self.token(s, retry).await?;
                match self
                    .cdn
                    .download_manifest(
                        self.id,
                        gid,
                        code,
                        s,
                        Some(&self.key),
                        None,
                        token.as_deref(),
                    )
                    .await
                {
                    Ok(m) => {
                        ensure!(
                            m.manifest_gid == gid
                                && m.depot_id == self.id
                                && !m.filenames_encrypted,
                            "Unexpected manifest"
                        );
                        return Ok(m);
                    }
                    Err(Error::HttpStatus(403)) if !retry => continue,
                    Err(_) => break,
                }
            }
        }
        bail!("Manifest request failed for depot {}", self.id)
    }
    pub async fn fetch(&self, c: &ChunkData) -> Result<(Vec<u8>, Duration, Duration)> {
        use sha1::{Digest, Sha1};
        let started = Instant::now();
        let lane = self.routes.lock().select(self.servers.len());
        let result = while_signed_in(&self.status, self.download(c, lane)).await;
        let network = started.elapsed();
        self.routes
            .lock()
            .finish(lane, network, c.compressed_length, result.is_ok());
        let raw = result?;
        let chunk = c.clone();
        let key = self.key.clone();
        let start = Instant::now();
        let bytes = tokio::task::spawn_blocking(move || {
            let bytes = steamwire::cdn::chunk::process_to_vec(&chunk, &raw, &key)?;
            ensure!(
                bytes.len() == chunk.uncompressed_length as usize
                    && Sha1::digest(&bytes)[..] == chunk.chunk_id[..],
                "Chunk validation failed"
            );
            Ok::<_, anyhow::Error>(bytes)
        })
        .await??;
        ensure!(self.status.borrow().is_none(), "Steam session ended");
        Ok((bytes, network, start.elapsed()))
    }
    async fn download(&self, c: &ChunkData, lane: usize) -> Result<Vec<u8>> {
        for attempt in 0..3 {
            if attempt > 0 {
                tokio::time::sleep(Duration::from_millis(150 << attempt)).await
            }
            let i = (lane + attempt) % self.servers.len();
            let s = &self.servers[i];
            for retry in [false, true] {
                let token = self.token(s, retry).await?;
                let result = self
                    .cdn
                    .download_depot_chunk(self.id, c, s, None, None, token.as_deref())
                    .await;
                match result {
                    Ok(raw) => return Ok(raw),
                    Err(Error::HttpStatus(403)) if !retry => continue,
                    Err(Error::HttpStatus(400..=499)) => bail!("CDN refused chunk"),
                    Err(_) => break,
                }
            }
        }
        bail!("Chunk fetch failed")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn steam_logoff_packet_requests_fresh_login() {
        use steamwire::{Event, Packet, ProtoMsg, protos::steam::CMsgClientLoggedOff};
        let msg = ProtoMsg::new(
            EMsg::ClientLoggedOff,
            CMsgClientLoggedOff {
                eresult: Some(EResult::Revoked.0),
            },
        );
        let packet = Packet::parse(msg.encode().into()).unwrap();
        assert_eq!(
            SessionEnd::from_event(Event::Message(packet)),
            Some(SessionEnd::SignedOut)
        );
        assert_eq!(
            SessionEnd::from_event(Event::Disconnected {
                user_initiated: false
            }),
            Some(SessionEnd::Offline)
        );
        assert_eq!(SessionEnd::from_event(Event::Lagged(1)), None);
    }
    #[test]
    fn lost_network_is_not_revocation() {
        for e in [
            EResult::Revoked,
            EResult::Expired,
            EResult::AccessDenied,
            EResult::LoggedInElsewhere,
            EResult::CachedCredentialInvalid,
            EResult::LogonSessionReplaced,
        ] {
            assert_eq!(SessionEnd::from_result(e), SessionEnd::SignedOut);
        }
        for e in [
            EResult::NoConnection,
            EResult::Timeout,
            EResult::RateLimitExceeded,
            EResult::ServiceUnavailable,
            EResult::TryAnotherCM,
        ] {
            assert_eq!(SessionEnd::from_result(e), SessionEnd::Offline);
        }
    }
    #[tokio::test]
    async fn logoff_cancels_pending_and_future_downloads() {
        let (signal, status) = tokio::sync::watch::channel(None);
        let work = while_signed_in(&status, async {
            signal.send_replace(Some(SessionEnd::SignedOut));
            std::future::pending::<Result<()>>().await
        });
        assert!(
            tokio::time::timeout(Duration::from_secs(1), work)
                .await
                .unwrap()
                .is_err()
        );
        assert!(
            while_signed_in::<()>(&status, async { panic!("download after logout") })
                .await
                .is_err()
        );
    }
}
