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
    Config, Error, SteamClient,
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

pub struct Session {
    client: SteamClient,
    pub profile: String,
}
impl Session {
    pub async fn connect(
        saved: bool,
        scan: bool,
        remember: bool,
        events: Option<&crate::gui::Reporter>,
    ) -> Result<Self> {
        // reqwest's provider-free rustls configuration needs a process provider.
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let path = session_path()?;
        let (client, mut callbacks) = SteamClient::connect(Config::default()).await?;
        tokio::spawn(async move { while callbacks.recv().await.is_some() {} });
        let auth = if scan {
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
            Some((tokens.account_name, Zeroizing::new(tokens.refresh_token)))
        } else if saved && path.try_exists()? {
            let bytes = Zeroizing::new(dpapi_unprotect(&fs::read(&path)?)?);
            let mut data: serde_json::Value = serde_json::from_slice(&bytes)?;
            let mut take = |key: &str| match data[key].take() {
                serde_json::Value::String(s) if !s.is_empty() => Ok(s),
                _ => bail!("Invalid saved session"),
            };
            Some((take("Account")?, Zeroizing::new(take("Token")?)))
        } else {
            None
        };
        let profile = if let Some((username, token)) = auth {
            let logon = client
                .log_on(LogOnDetails {
                    username: username.clone(),
                    access_token: Some(token.to_string()),
                    login_id: Some(std::process::id()),
                    should_remember_password: saved || remember,
                    ..Default::default()
                })
                .await
                .context("Steam login failed. Renew using steamfs login")?;
            if remember {
                let plain =
                    Zeroizing::new(serde_json::to_vec(&std::collections::BTreeMap::from([
                        ("Account", username.as_str()),
                        ("Token", token.as_str()),
                    ]))?);
                fs::create_dir_all(home()?)?;
                let mut tmp = tempfile::NamedTempFile::new_in(home()?)?;
                tmp.write_all(&dpapi_protect(&plain)?)?;
                tmp.as_file().sync_all()?;
                tmp.persist(path)?;
            }
            logon.steam_id.as_u64().to_string()
        } else {
            client.log_on_anonymous().await?;
            "anonymous".into()
        };
        Ok(Self { client, profile })
    }

    pub async fn games(&self) -> Result<Vec<(u32, String)>> {
        if self.profile == "anonymous" {
            let ids = local_ids()?;
            let mut games = Vec::new();
            for batch in ids.chunks(50) {
                let req: Vec<_> = batch.iter().copied().map(PicsRequest::from).collect();
                for (id, info) in self.client.pics_get_product_info(&req, &[]).await?.apps {
                    if let Some(title) = info.key_values["common"]["name"].as_str() {
                        games.push((id, title.to_owned()))
                    }
                }
            }
            return Ok(games);
        }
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

    pub async fn load(
        &self,
        app: u32,
        only: Option<u32>,
    ) -> Result<Vec<(Arc<Depot>, DepotManifest)>> {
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
        let depots = &info.apps.get(&app).context("No app info")?.key_values["depots"];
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
        let mut servers = self.client.get_servers_for_steam_pipe(None, None).await?;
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
        Ok(result)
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
fn local_ids() -> Result<Vec<u32>> {
    use winreg::{RegKey, enums::HKEY_CURRENT_USER};
    let steam = RegKey::predef(HKEY_CURRENT_USER).open_subkey(r"Software\Valve\Steam")?;
    let path = PathBuf::from(steam.get_value::<String, _>("SteamPath")?);
    let mut ids = std::collections::BTreeSet::<u32>::new();
    if let Ok(user) = steam
        .open_subkey("ActiveProcess")
        .and_then(|k| k.get_value::<u32, _>("ActiveUser"))
        && let Ok(items) = fs::read_dir(
            path.join("userdata")
                .join(user.to_string())
                .join("config/librarycache"),
        )
    {
        for e in items.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|s| s == "json")
                && let Some(n) = p.file_stem().and_then(|s| s.to_str()?.parse::<u32>().ok())
            {
                ids.insert(n);
            }
        }
    }
    if let Ok(v) = KeyValue::load_text(path.join("steamapps/libraryfolders.vdf")) {
        for folder in v.children() {
            for app in folder["apps"].children() {
                if let Ok(id) = app.name.parse::<u32>() {
                    ids.insert(id);
                }
            }
        }
    }
    Ok(ids
        .into_iter()
        .filter(|&i| i > 0 && i < i32::MAX as u32)
        .collect())
}

pub struct Depot {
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
        let result = self.download(c, lane).await;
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
